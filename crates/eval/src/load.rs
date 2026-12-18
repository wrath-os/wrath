//! Finding and reading the files of a configuration tree.
//!
//! A configuration is `system.toml`, everything under `services/`, and `users/<name>.toml`,
//! which configures the user `<name>`. Any file can pull in more files with
//! `include = ["profiles/laptop.toml"]`; paths are relative to the configuration root and an
//! included file configures the same scope as the file that includes it. A file included with
//! `{ path = "...", as = "defaults" }` gives defaults, and so does everything it includes.

use std::collections::{BTreeMap, HashMap};
use std::io;

use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::caches::{CACHES, DeclaredCache};
use crate::diag::Diagnostic;
use crate::fs::ConfigFs;
use crate::path::OptionPath;
use crate::platform::{self, PLATFORM, Platform};
use crate::project_modules::{self, Listed, MODULES, ModuleSet};
use crate::source::{FileId, Sources, Span};
use crate::suggest::did_you_mean;
use crate::walk::{MACHINE, only_keys};

/// The key that includes other files. It's only recognised at the top of a file.
pub(crate) const INCLUDE: &str = "include";
/// The key in `[machine]` that names the machine's hardware profile, and the directory profiles
/// are in.
pub const HARDWARE: &str = "hardware";
const HARDWARE_DIR: &str = "hardware";
/// How a profile in grapes is named, as `grapes:framework-desktop`.
const FROM_GRAPES: &str = "grapes:";
/// The table of sources, read while loading from files at the top of the configuration.
pub(crate) const SOURCES: &str = "sources";

#[derive(Debug, Clone)]
pub(crate) struct LoadedFile {
    pub file: FileId,
    /// The option the file's top-level keys belong to.
    pub root: OptionPath,
    /// Whether the file is one of the configuration's own, where `include`, `[sources]` and
    /// `[machine]` are read, as opposed to a file that configures one user of a system.
    pub frame: bool,
    /// Whether the configuration starts from this file, rather than only reaching it through
    /// includes.
    pub start: bool,
    /// Whether this is the file the configuration starts from, where `platform` is chosen.
    pub starting: bool,
    /// Where the file is included from.
    pub inclusions: Vec<Inclusion>,
    /// Whether the file's values are defaults: it's included as defaults, or from a file that is.
    pub defaults: bool,
    /// Whether the file is the machine's hardware profile, or one it includes, which may only set
    /// hardware options.
    pub profile: bool,
}

/// An include entry naming a file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Inclusion {
    /// The entry, in the including file.
    pub at: Span,
    /// Written `as = "defaults"`.
    pub as_defaults: bool,
}

/// What loading a configuration found.
pub(crate) struct Loaded {
    pub files: Vec<LoadedFile>,
    pub diagnostics: Vec<Diagnostic>,
    /// The role it started from.
    pub role: Option<String>,
    /// Sources by name, from `[sources]` in its local files.
    pub sources: BTreeMap<String, DeclaredSource>,
    /// Caches by name, from `[caches]` in its local files.
    pub caches: BTreeMap<String, DeclaredCache>,
    /// The platform the starting file chooses.
    pub platform: Platform,
    /// Where a project takes modules from, when its files list them.
    pub modules: Option<Vec<ModuleSet>>,
    /// The hardware profile the machine is said to be, as it's named.
    pub hardware: Option<String>,
}

/// Loads the files of a configuration, starting from `role_given`, or else its only role or
/// `system.toml`, and the hardware profile it names or `hardware_given` names. Files included
/// from sources are loaded last, once every local file has said which sources there are.
pub(crate) fn load(
    fs: &dyn ConfigFs,
    sources: &mut Sources,
    kind: ConfigKind,
    user: Option<&str>,
    role_given: Option<&str>,
    hardware_given: Option<&str>,
) -> Loaded {
    let root = match (kind, user) {
        (ConfigKind::Home, Some(user)) => OptionPath::root().child("users").child(user),
        _ => OptionPath::root(),
    };
    let mut loader = Loader {
        fs,
        sources,
        root: root.clone(),
        files: Vec::new(),
        seen: HashMap::new(),
        declared: BTreeMap::new(),
        caches: BTreeMap::new(),
        public_off: None,
        pending: Vec::new(),
        trees: HashMap::new(),
        diagnostics: Vec::new(),
        kind,
        starting: None,
        platform: Platform::Grapes,
        modules: None,
        profile: false,
        hardware: None,
    };
    // A machine's record names its hardware, as it names its role, where it's quoted from.
    if let Some(name) = hardware_given {
        let file = loader
            .sources
            .add("the machine's record", format!("{name}\n"));
        loader.hardware = Some((name.to_owned(), Span::new(file, 0..name.len())));
    }
    let start = match kind {
        ConfigKind::System => starting_file(fs, role_given),
        ConfigKind::Project => project_file(fs),
        ConfigKind::Home => home_file(fs, user),
    };
    let role = match start {
        Ok(path) => {
            loader.starting = Some(path.clone());
            loader.add(None, &path, &root, None);
            path.strip_prefix("roles/")
                .and_then(|name| name.strip_suffix(".toml"))
                .map(str::to_owned)
        }
        Err(diagnostic) => {
            loader.diagnostics.push(diagnostic);
            None
        }
    };
    // A project's own directories belong to the project, not its configuration.
    if kind == ConfigKind::System {
        loader.add_listed("services", |_| Some(OptionPath::root()));
        loader.add_listed("users", |path| {
            let name = path.strip_prefix("users/")?.strip_suffix(".toml")?;
            (!name.contains('/')).then(|| OptionPath::root().child("users").child(name))
        });
    }
    loader.add_profile(&root);
    for (include, root, profile) in std::mem::take(&mut loader.pending) {
        loader.profile = profile;
        loader.add_from_source(include, &root);
    }
    loader.profile = false;
    crate::caches::with_public(&mut loader.caches, loader.public_off);
    let modules = loader
        .modules
        .map(|listed| project_modules::resolve(listed, &loader.declared, &mut loader.diagnostics));
    let mut diagnostics = loader.diagnostics;
    diagnostics.extend(mark_defaults(&mut loader.files, loader.sources));
    Loaded {
        files: loader.files,
        diagnostics,
        role,
        sources: loader.declared,
        caches: loader.caches,
        platform: loader.platform,
        modules,
        hardware: loader.hardware.map(|(name, _)| name),
    }
}

struct Loader<'a> {
    fs: &'a dyn ConfigFs,
    sources: &'a mut Sources,
    /// What the configuration's own files configure: everything, or a home's `users.<name>`.
    root: OptionPath,
    files: Vec<LoadedFile>,
    /// Each file read or being read, by its source and path, with its index in `files` once it
    /// has one.
    seen: HashMap<(Option<String>, String), Option<usize>>,
    declared: BTreeMap<String, DeclaredSource>,
    caches: BTreeMap<String, DeclaredCache>,
    /// Where a local file turns the public cache off.
    public_off: Option<Span>,
    /// Includes from sources, loaded once every local file is, with the root they configure and
    /// whether they're part of the hardware profile.
    pending: Vec<(Include, OptionPath, bool)>,
    /// The files of each source fetched so far, or `None` when it couldn't be.
    trees: HashMap<String, Option<Box<dyn ConfigFs>>>,
    diagnostics: Vec<Diagnostic>,
    kind: ConfigKind,
    /// The file the configuration starts from.
    starting: Option<String>,
    platform: Platform,
    /// `modules` as a project's files list them, in order.
    modules: Option<Vec<Listed>>,
    /// Whether the files being added are the hardware profile's.
    profile: bool,
    /// The hardware profile, as it's named and where.
    hardware: Option<(String, Span)>,
}

impl Loader<'_> {
    fn add_listed(&mut self, dir: &str, root: impl Fn(&str) -> Option<OptionPath>) {
        match self.fs.toml_files(dir) {
            Ok(paths) => {
                for path in paths {
                    match root(&path) {
                        Some(root) => self.add(None, &path, &root, None),
                        None => self.diagnostics.push(
                            Diagnostic::error(format!(
                                "`{}` is not loaded",
                                self.fs.display(&path)
                            ))
                            .note(format!(
                                "help: files in `{dir}/` must be directly in it, or included \
                                 from another file"
                            )),
                        ),
                    }
                }
            }
            Err(e) => self.diagnostics.push(Diagnostic::error(format!(
                "cannot list `{}`: {e}",
                self.fs.display(dir)
            ))),
        }
    }

    /// Reads `modules` in `file`, which only a project's own files have.
    fn list_modules(&mut self, value: &Spanned<DeValue<'_>>, file: FileId, origin: Option<&str>) {
        let at = Span::new(file, value.span());
        let refused = match (self.kind, origin) {
            (ConfigKind::Project, None) => {
                let listed = project_modules::parse(value, file, &mut self.diagnostics);
                self.modules.get_or_insert_default().extend(listed);
                return;
            }
            (ConfigKind::Project, Some(name)) => {
                Diagnostic::error(format!("a file from source `{name}` can't list modules"))
                    .note("help: list them in the project's own files")
            }
            (ConfigKind::System, _) => Diagnostic::error("only a project lists its modules")
                .note("help: a system's modules come from its `platform`"),
            (ConfigKind::Home, _) => Diagnostic::error("only a project lists its modules"),
        };
        self.diagnostics.push(refused.label(at, "listed here"));
    }

    /// Reads `[machine] hardware`, the profile a machine with one configuration is, from the file
    /// the configuration starts from. Machines with roles are named in `machines.toml`.
    fn read_hardware(&mut self, table: &DeTable<'_>, file: FileId, path: &str, starting: bool) {
        let Some(DeValue::Table(machine)) = table.get(MACHINE).map(Spanned::get_ref) else {
            return;
        };
        let Some(value) = machine.get(HARDWARE) else {
            return;
        };
        let at = Span::new(file, value.span());
        let DeValue::String(name) = value.get_ref() else {
            return self.diagnostics.push(
                Diagnostic::error("`machine.hardware` names a hardware profile")
                    .label(at, "expected a name, such as \"framework-desktop\""),
            );
        };
        if path.starts_with("roles/") {
            return self.diagnostics.push(
                Diagnostic::error("a role doesn't say what hardware its machines are")
                    .label(at, "named here")
                    .note(
                        "help: name each machine's in `machines.toml`, such as \
                         `w-01 = { role = \"worker\", hardware = \"server\" }`",
                    ),
            );
        }
        if !starting {
            return self.diagnostics.push(
                Diagnostic::error(
                    "the hardware is named in the file the configuration starts from",
                )
                .label(at, "named here")
                .note("help: move it to `system.toml`"),
            );
        }
        self.hardware = Some((name.to_string(), at));
    }

    /// Loads the hardware profile the machine is said to be: `hardware/NAME.toml`, or grapes'
    /// for `grapes:NAME`.
    fn add_profile(&mut self, root: &OptionPath) {
        let Some((name, at)) = self.hardware.clone() else {
            return;
        };
        let (source, profile) = match name.strip_prefix(FROM_GRAPES) {
            Some(profile) => (Some("grapes"), profile),
            None => (None, name.as_str()),
        };
        let fitting = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if profile.is_empty() || !profile.chars().all(fitting) {
            return self.diagnostics.push(
                Diagnostic::error(format!("`{name}` isn't the name of a hardware profile")).label(
                    at,
                    "such as `framework-desktop`, or `grapes:framework-desktop`",
                ),
            );
        }
        let path = format!("{HARDWARE_DIR}/{profile}.toml");
        let inclusion = Inclusion {
            at,
            as_defaults: false,
        };
        match source {
            Some(source) => {
                self.declared
                    .entry(source.to_owned())
                    .or_insert_with(|| DeclaredSource {
                        url: GRAPES_URL.to_owned(),
                        at,
                        follow_system: true,
                    });
                let include = Include {
                    path,
                    source: Some((source.to_owned(), at)),
                    inclusion,
                };
                self.pending.push((include, root.clone(), true));
            }
            None if self.fs.read(&path).is_err() => {
                let known: Vec<String> = self
                    .fs
                    .toml_files(HARDWARE_DIR)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|path| {
                        let name = path.strip_prefix("hardware/")?.strip_suffix(".toml")?;
                        Some(format!("`{name}`"))
                    })
                    .collect();
                let note = if known.is_empty() {
                    format!("help: write `{path}`, or name one of grapes' as `grapes:{profile}`")
                } else {
                    format!("this configuration's profiles are {}", known.join(", "))
                };
                self.diagnostics.push(
                    Diagnostic::error(format!("there's no hardware profile `{name}`"))
                        .label(at, "named here")
                        .note(note),
                );
            }
            None => {
                self.profile = true;
                self.add(None, &path, root, Some(inclusion));
                self.profile = false;
            }
        }
    }

    /// Loads a file included from a source, fetching the source the first time.
    fn add_from_source(&mut self, include: Include, root: &OptionPath) {
        let Some((name, name_at)) = include.source else {
            return;
        };
        // Grapes is always there, declared or not, as the set modules come from.
        let Some(url) = self
            .declared
            .get(&name)
            .map(|declared| declared.url.clone())
            .or_else(|| (name == "grapes").then(|| GRAPES_URL.to_owned()))
        else {
            let note = did_you_mean(&name, self.declared.keys()).unwrap_or_else(|| {
                format!("help: declare it with `[sources.{name}]` and the `url` it follows")
            });
            return self.diagnostics.push(
                Diagnostic::error(format!("there's no source `{name}`"))
                    .label(name_at, "included from here")
                    .note(note),
            );
        };
        let tree =
            self.trees
                .entry(name.clone())
                .or_insert_with(|| match self.fs.source(&name, &url) {
                    Ok(tree) => Some(tree),
                    Err(message) => {
                        self.diagnostics.push(
                            Diagnostic::error(format!("cannot fetch source `{name}`: {message}"))
                                .label(name_at, "included from here"),
                        );
                        None
                    }
                });
        if tree.is_some() {
            self.add(Some(&name), &include.path, root, Some(include.inclusion));
        }
    }

    /// Reads a file and the files it includes, from the source `origin` or else the
    /// configuration. `inclusion` is the include entry naming it, `None` for a file the
    /// configuration starts from.
    fn add(
        &mut self,
        origin: Option<&str>,
        path: &str,
        root: &OptionPath,
        inclusion: Option<Inclusion>,
    ) {
        let included_at = inclusion.map(|inclusion| inclusion.at);
        let key = (origin.map(str::to_owned), path.to_owned());
        if let Some(&index) = self.seen.get(&key) {
            if let Some(index) = index {
                let loaded = &mut self.files[index];
                match inclusion {
                    Some(inclusion) => loaded.inclusions.push(inclusion),
                    None => loaded.start = true,
                }
            }
            return;
        }
        self.seen.insert(key.clone(), None);
        let (read, display) = match origin {
            None => (self.fs.read(path), self.fs.display(path)),
            Some(name) => {
                let tree = self.trees[name]
                    .as_ref()
                    .expect("only fetched sources are read");
                (tree.read(path), format!("{name}:{path}"))
            }
        };
        let text = match read {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound && included_at.is_none() => {
                self.diagnostics.push(
                    Diagnostic::error(format!("`{display}` does not exist"))
                        .note("help: every configuration starts from `system.toml`"),
                );
                return;
            }
            Err(e) => {
                self.diagnostics.push(
                    Diagnostic::error(format!("cannot read `{display}`: {e}"))
                        .label_opt(included_at, "included here"),
                );
                return;
            }
        };
        let file = self.sources.add(display, text);
        self.seen.insert(key, Some(self.files.len()));
        let frame = *root == self.root;
        let starting = origin.is_none() && self.starting.as_deref() == Some(path);
        self.files.push(LoadedFile {
            file,
            root: root.clone(),
            frame,
            start: inclusion.is_none() && !self.profile,
            starting,
            inclusions: inclusion.into_iter().collect(),
            defaults: false,
            profile: self.profile,
        });
        // Owned, so the loader can change while the table is read.
        let text = self.sources.text(file).to_owned();
        let table = match DeTable::parse(&text) {
            Ok(table) => table,
            Err(e) => {
                let message = e.message().trim().replace('\n', "; ");
                self.diagnostics.push(
                    Diagnostic::error("invalid TOML")
                        .label_opt(e.span().map(|range| Span::new(file, range)), message),
                );
                return;
            }
        };
        let user = path
            .strip_prefix("users/")
            .and_then(|rest| rest.strip_suffix(".toml"));
        if let (None, Some(name), Some(header)) = (origin, user, table.get_ref().get("users"))
            && *root == OptionPath::root().child("users").child(name)
        {
            let shown = self.fs.display(path);
            self.diagnostics.push(
                Diagnostic::error(format!("`{shown}` configures `users.{name}` already"))
                    .label(Span::new(file, header.span()), "not needed here")
                    .note(format!(
                        "help: write its settings at the top of the file, without `[users.{name}]`"
                    )),
            );
            self.files.pop();
            self.seen.insert((None, path.to_owned()), None);
            return;
        }
        if let Some(sources) = table.get_ref().get(SOURCES).filter(|_| frame) {
            match origin {
                None => self.declare(sources, file),
                Some(name) => self.diagnostics.push(
                    Diagnostic::error(format!("a file from source `{name}` can't declare sources"))
                        .label(Span::new(file, sources.span()), "declared here")
                        .note("help: declare it in the configuration that includes this file"),
                ),
            }
        }
        if let Some(caches) = table.get_ref().get(CACHES).filter(|_| frame) {
            match origin {
                None => crate::caches::declare(
                    caches,
                    file,
                    self.kind,
                    &mut self.caches,
                    &mut self.public_off,
                    &mut self.diagnostics,
                ),
                Some(name) => self.diagnostics.push(
                    Diagnostic::error(format!("a file from source `{name}` can't declare caches"))
                        .label(Span::new(file, caches.span()), "declared here")
                        .note("help: declare it in the configuration that includes this file"),
                ),
            }
        }
        if frame && origin.is_none() {
            self.read_hardware(table.get_ref(), file, path, starting);
        }
        if let Some(value) = table.get_ref().get(PLATFORM).filter(|_| starting) {
            if self.kind == ConfigKind::System {
                match platform::parse(value, file, &self.declared) {
                    Ok(chosen) => self.platform = chosen,
                    Err(diagnostic) => self.diagnostics.push(diagnostic),
                }
            } else {
                self.diagnostics.push(
                    Diagnostic::error("only a system chooses its platform")
                        .label(Span::new(file, value.span()), "chosen here"),
                );
            }
        }
        if let Some(value) = table.get_ref().get(MODULES).filter(|_| frame) {
            self.list_modules(value, file, origin);
        }
        let (includes, diagnostics) = includes(table.get_ref(), file);
        self.diagnostics.extend(diagnostics);
        for include in includes {
            match (&include.source, origin) {
                (Some(_), None) => self.pending.push((include, root.clone(), self.profile)),
                (Some((name, at)), Some(own)) if name != own => self.diagnostics.push(
                    Diagnostic::error(format!(
                        "a file from source `{own}` can't include files from `{name}`"
                    ))
                    .label(*at, "included here")
                    .note(
                        "help: include it from the configuration, which says which sources it \
                         uses",
                    ),
                ),
                (None, None)
                    if include.path.contains('*')
                        || (self.kind == ConfigKind::System && listed(&include.path)) =>
                {
                    self.diagnostics.push(not_includable(&include, self.kind));
                }
                (None, _) | (Some(_), Some(_)) => {
                    self.add(origin, &include.path, root, Some(include.inclusion));
                }
            }
        }
    }

    /// Reads `[sources]` from a local file.
    fn declare(&mut self, value: &Spanned<DeValue<'_>>, file: FileId) {
        let DeValue::Table(sources) = value.get_ref() else {
            return self.diagnostics.push(
                Diagnostic::error("`sources` is a table of sources by name")
                    .label(Span::new(file, value.span()), "expected `[sources.NAME]`")
                    .note("help: for example `[sources.stable]` with `url = \"github:...\"`"),
            );
        };
        for (name, source) in sources.iter() {
            let name = name.get_ref();
            let declared = match source_url(name, source, file, Some(self.kind)) {
                Ok(found) => found,
                Err(diagnostic) => {
                    self.diagnostics.push(diagnostic);
                    continue;
                }
            };
            match self.declared.get(name.as_ref()) {
                None => {
                    self.declared.insert(name.to_string(), declared);
                }
                Some(existing)
                    if existing.url == declared.url
                        && existing.follow_system == declared.follow_system => {}
                Some(existing) => self.diagnostics.push(
                    Diagnostic::error(format!("source `{name}` is defined twice, differently"))
                        .label(existing.at, format!("follows {}", existing.url))
                        .label(declared.at, format!("follows {}", declared.url)),
                ),
            }
        }
    }
}

/// Whether a system loads the file at `path` on its own: those directly in `services/`, and a
/// user's file in `users/`.
fn listed(path: &str) -> bool {
    ["services/", "users/"].iter().any(|dir| {
        path.strip_prefix(dir)
            .is_some_and(|rest| rest.ends_with(".toml") && !rest.contains('/'))
    })
}

/// The error for including `include`: a pattern of files, or one a system loads on its own.
fn not_includable(include: &Include, kind: ConfigKind) -> Diagnostic {
    let message = if include.path.contains('*') {
        format!(
            "`{}` is a pattern, and `include` takes file names",
            include.path
        )
    } else {
        format!("`{}` is loaded on its own", include.path)
    };
    let diagnostic = Diagnostic::error(message).label(include.inclusion.at, "included here");
    if kind != ConfigKind::System {
        return diagnostic.note("help: name each file to include");
    }
    diagnostic.note(
        "help: every file in `services/` and `users/` is loaded without being included, and \
             `users/NAME.toml` configures `users.NAME`; leave them out of `include`",
    )
}

/// One entry of a file's `include` list.
struct Include {
    path: String,
    /// The source it's from, written `source = "..."`, and where.
    source: Option<(String, Span)>,
    inclusion: Inclusion,
}

fn includes(table: &DeTable<'_>, file: FileId) -> (Vec<Include>, Vec<Diagnostic>) {
    let Some(value) = table.get(INCLUDE) else {
        return (Vec::new(), Vec::new());
    };
    let DeValue::Array(items) = value.get_ref() else {
        return (
            Vec::new(),
            vec![invalid_include(Span::new(file, value.span()))],
        );
    };
    let mut found = Vec::new();
    let mut diagnostics = Vec::new();
    for item in items {
        match include(item, file) {
            Ok(include) => found.push(include),
            Err(diagnostic) => diagnostics.push(diagnostic),
        }
    }
    (found, diagnostics)
}

/// An include entry: a path, or `{ path = "...", source = "...", as = "defaults" }`.
fn include(item: &Spanned<DeValue<'_>>, file: FileId) -> Result<Include, Diagnostic> {
    let at = Span::new(file, item.span());
    let (path, source, as_defaults) = match item.get_ref() {
        DeValue::String(_) => (item, None, false),
        DeValue::Table(table) => {
            only_keys(table, &["path", "source", "as"], "an include", file)?;
            let as_defaults = match table.get("as") {
                None => false,
                Some(how) => match how.get_ref() {
                    DeValue::String(value) if value == "defaults" => true,
                    _ => {
                        return Err(Diagnostic::error("`as` can only be \"defaults\"")
                            .label(Span::new(file, how.span()), "expected \"defaults\""));
                    }
                },
            };
            let source = match table.get("source") {
                None => None,
                Some(source) => match source.get_ref() {
                    DeValue::String(name) => {
                        Some((name.to_string(), Span::new(file, source.span())))
                    }
                    _ => {
                        return Err(Diagnostic::error("`source` names a source")
                            .label(Span::new(file, source.span()), "expected a string"));
                    }
                },
            };
            let path = table.get("path").ok_or_else(|| {
                Diagnostic::error("an include needs `path`").label(at, "add `path = \"...\"`")
            })?;
            (path, source, as_defaults)
        }
        _ => return Err(invalid_include(at)),
    };
    let span = Span::new(file, path.span());
    match path.get_ref() {
        DeValue::String(path) if !path.starts_with('/') => Ok(Include {
            path: path.to_string(),
            source,
            inclusion: Inclusion {
                at: span,
                as_defaults,
            },
        }),
        DeValue::String(_) => Err(Diagnostic::error("included paths are relative")
            .label(span, "relative to the configuration root")),
        _ => Err(invalid_include(span)),
    }
}

fn invalid_include(span: Span) -> Diagnostic {
    Diagnostic::error("`include` must be a list of file paths")
        .label(
            span,
            "expected a path, or `{ path = \"...\", as = \"defaults\" }`",
        )
        .note("help: for example `include = [\"profiles/laptop.toml\"]`")
}

/// A source as a configuration declares it: the URL it follows, and where that's written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredSource {
    pub url: String,
    pub at: Span,
    /// Whether a home uses the system's version of it, when the system has it too.
    pub follow_system: bool,
}

/// Works out which files give defaults: those included as defaults, and everything they include.
/// A file reached both that way and as values is an error, since its values can't be both.
fn mark_defaults(files: &mut [LoadedFile], sources: &Sources) -> Vec<Diagnostic> {
    let index: HashMap<FileId, usize> = files
        .iter()
        .enumerate()
        .map(|(index, loaded)| (loaded.file, index))
        .collect();
    // For each file, the inclusion that makes it defaults, and how it's reached as values: as a
    // starting file (`Some(None)`) or through an inclusion.
    let mut as_defaults: Vec<Option<Inclusion>> = vec![None; files.len()];
    let mut as_values: Vec<Option<Option<Span>>> = files
        .iter()
        .map(|loaded| loaded.start.then_some(None))
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        for (file, loaded) in files.iter().enumerate() {
            for inclusion in &loaded.inclusions {
                let Some(&includer) = index.get(&inclusion.at.file) else {
                    continue;
                };
                if inclusion.as_defaults || as_defaults[includer].is_some() {
                    if as_defaults[file].is_none() {
                        as_defaults[file] = Some(*inclusion);
                        changed = true;
                    }
                } else if as_values[includer].is_some() && as_values[file].is_none() {
                    as_values[file] = Some(Some(inclusion.at));
                    changed = true;
                }
            }
        }
    }
    let mut diagnostics = Vec::new();
    for ((loaded, defaults), values) in files.iter_mut().zip(as_defaults).zip(as_values) {
        let Some(defaults) = defaults else {
            continue;
        };
        loaded.defaults = true;
        let Some(values) = values else {
            continue;
        };
        let how = if defaults.as_defaults {
            "included as defaults here"
        } else {
            "included from a file that's included as defaults"
        };
        let mut diagnostic = Diagnostic::error(format!(
            "`{}` is included both as defaults and as values",
            sources.name(loaded.file)
        ))
        .label(defaults.at, how);
        diagnostic = match values {
            Some(at) => diagnostic.label(at, "included as values here"),
            None => diagnostic.note("it's also part of the configuration on its own"),
        };
        diagnostics.push(
            diagnostic
                .note("help: include it one way; a file's values are defaults or they aren't"),
        );
    }
    diagnostics
}

/// The size of configuration being evaluated, which decides the file it starts from and the
/// modules it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigKind {
    /// A machine: `system.toml` or a role, with `services/` and `users/`.
    System,
    /// A project's development environment: `wrath.toml`, or `wrath.local.toml` over it.
    Project,
    /// One user's own home: `home.toml`, configuring their entry in `users`.
    Home,
}

const PROJECT: &str = "wrath.toml";
const HOME: &str = "home.toml";
const PROJECT_LOCAL: &str = "wrath.local.toml";

/// The file a project starts from: the local file when there is one, so its owner can change
/// anything in the project.
fn project_file(fs: &dyn ConfigFs) -> Result<String, Diagnostic> {
    if fs.read(PROJECT_LOCAL).is_ok() {
        return Ok(PROJECT_LOCAL.to_owned());
    }
    if fs.read(PROJECT).is_ok() {
        return Ok(PROJECT.to_owned());
    }
    Err(
        Diagnostic::error(format!("`{}` does not exist", fs.display(PROJECT)))
            .note("help: a project starts from `wrath.toml`"),
    )
}

/// The file a user's own configuration starts from.
fn home_file(fs: &dyn ConfigFs, user: Option<&str>) -> Result<String, Diagnostic> {
    if user.is_none() {
        return Err(Diagnostic::error(
            "a home configuration needs the user it belongs to",
        ));
    }
    match fs.read(HOME) {
        Ok(_) => Ok(HOME.to_owned()),
        Err(_) => Err(
            Diagnostic::error(format!("`{}` does not exist", fs.display(HOME)))
                .note("help: a user's own configuration starts from `home.toml`"),
        ),
    }
}

/// The kind of configuration in `fs`: a system when it has `system.toml` or roles, a project when
/// it has `wrath.toml` or `wrath.local.toml`, a home when it has `home.toml`, otherwise a system.
pub fn kind_of(fs: &dyn ConfigFs) -> ConfigKind {
    let project = [PROJECT, PROJECT_LOCAL]
        .iter()
        .any(|file| fs.read(file).is_ok());
    let system = fs.read(SYSTEM).is_ok() || roles(fs).is_ok_and(|roles| !roles.is_empty());
    let home = fs.read(HOME).is_ok();
    match (system, project, home) {
        (false, true, _) => ConfigKind::Project,
        (false, false, true) => ConfigKind::Home,
        _ => ConfigKind::System,
    }
}

/// The roles a configuration has: the names of the files directly in `roles/`, sorted. None when
/// it describes one machine in `system.toml`.
pub fn roles(fs: &dyn ConfigFs) -> io::Result<Vec<String>> {
    Ok(fs
        .toml_files(ROLES)?
        .iter()
        .filter_map(|path| {
            let name = path.strip_prefix("roles/")?.strip_suffix(".toml")?;
            (!name.contains('/')).then(|| name.to_owned())
        })
        .collect())
}

const ROLES: &str = "roles";
const SYSTEM: &str = "system.toml";

/// The file the configuration starts from: `system.toml`, or `roles/<role>.toml` when it has
/// roles. A configuration with one role starts from it without being given its name.
pub fn starting_file(fs: &dyn ConfigFs, role: Option<&str>) -> Result<String, Diagnostic> {
    let roles = roles(fs)
        .map_err(|e| Diagnostic::error(format!("cannot list `{}`: {e}", fs.display(ROLES))))?;
    let role = match (role, roles.as_slice()) {
        (None, [only]) => Some(only.as_str()),
        _ => role,
    };
    if roles.is_empty() {
        return match role {
            None => Ok(SYSTEM.to_owned()),
            Some(role) => Err(Diagnostic::error(format!(
                "there's no role `{role}`: this configuration describes one machine"
            ))
            .note("help: roles are files in `roles/`, used instead of `system.toml`")),
        };
    }
    if fs.read(SYSTEM).is_ok() {
        return Err(Diagnostic::error(
            "this configuration has both `system.toml` and `roles/`",
        )
        .note(
            "help: a configuration describes one machine in `system.toml`, or kinds of machines \
             in `roles/`",
        ));
    }
    let list = roles.join(", ");
    match role {
        None => Err(Diagnostic::error(format!(
            "this configuration has roles, so it needs one: {list}"
        ))
        .note("help: pick one with `--role NAME`, or name this machine in `machines.toml`")),
        Some(role) if roles.iter().any(|name| name == role) => Ok(format!("roles/{role}.toml")),
        Some(role) => {
            let mut diagnostic = Diagnostic::error(format!("there's no role `{role}`"))
                .note(format!("the roles are {list}"));
            if let Some(note) = did_you_mean(role, &roles) {
                diagnostic = diagnostic.note(note);
            }
            Err(diagnostic)
        }
    }
}

/// Where grapes is when a configuration doesn't say.
pub const GRAPES_URL: &str = "github:wrath-os/grapes";

/// One source, `[sources.NAME]` with `url = "..."`, and where it's written. Grapes needs no
/// `url`. A home's sources may say `follow_system = false`; `kind` is `None` where the kind
/// isn't known yet, which takes it from anything.
pub(crate) fn source_url(
    name: &str,
    source: &Spanned<DeValue<'_>>,
    file: FileId,
    kind: Option<ConfigKind>,
) -> Result<DeclaredSource, Diagnostic> {
    let span = Span::new(file, source.span());
    if name.is_empty() || name.contains('#') {
        return Err(
            Diagnostic::error(format!("source name `{name}` can't have `#` in it"))
                .label(span, "packages name a source as `NAME#package`"),
        );
    }
    let DeValue::Table(table) = source.get_ref() else {
        return Err(
            Diagnostic::error(format!("source `{name}` is a table with its `url`"))
                .label(span, "expected `{ url = \"...\" }`"),
        );
    };
    let home = kind.is_none_or(|kind| kind == ConfigKind::Home);
    if !home
        && let Some((key, _)) = table
            .iter()
            .find(|(key, _)| key.get_ref() == "follow_system")
    {
        return Err(Diagnostic::error(
            "`follow_system` is for a home's sources, which can use the system's",
        )
        .label(Span::new(file, key.span()), "only in `home.toml`"));
    }
    let keys: &[&str] = if home {
        &["url", "follow_system"]
    } else {
        &["url"]
    };
    only_keys(table, keys, "a source", file)?;
    let follow_system = match table.get("follow_system").map(|v| (v.get_ref(), v.span())) {
        None => true,
        Some((DeValue::Boolean(follow), _)) => *follow,
        Some((other, at)) => {
            return Err(Diagnostic::error(format!(
                "`follow_system` is true or false, found {}",
                other.type_str()
            ))
            .label(Span::new(file, at), "expected `true` or `false`"));
        }
    };
    let (url, at) = match table.get("url") {
        Some(url) => match url.get_ref() {
            DeValue::String(text) => (text.to_string(), Span::new(file, url.span())),
            other => {
                return Err(Diagnostic::error(format!(
                    "a source's `url` is a string, found {}",
                    other.type_str()
                ))
                .label(
                    Span::new(file, url.span()),
                    "expected a URL such as `github:owner/repo`",
                ));
            }
        },
        None if name == "grapes" => (GRAPES_URL.to_owned(), span),
        None => {
            return Err(Diagnostic::error(format!("source `{name}` has no `url`"))
                .label(span, "expected `url = \"...\"`"));
        }
    };
    Ok(DeclaredSource {
        url,
        at,
        follow_system,
    })
}
