//! `wrath run` and `wrath shell`: packages without installing them. A package is built from the
//! recipes of the wrath that runs, into its store, and nothing in the configuration is written.

use std::ffi::{OsStr, OsString};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use wrath_build::whole;
use wrath_eval::Generator;
use wrath_model::{Model, WRATH_SOURCE, package_source};

use crate::project;

/// Runs `package`'s program with `args`, in place of this process: the one named like the
/// package, or its only one.
pub fn run(model: Model, package: &str, args: &[String]) -> Result<ExitCode, String> {
    Err(exec(program(&model, package)?.args(args)))
}

/// `package`'s program, as [`run`] runs it: the one named like the package, or its only one.
pub fn program(model: &Model, package: &str) -> Result<Command, String> {
    let environment = Environment::build(model, &[package.to_owned()], None)?;
    let name = &environment.packages[0];
    let programs = environment.programs();
    let program = if programs.contains(name) {
        name
    } else if let [only] = programs.as_slice() {
        only
    } else {
        return Err(format!(
            "`{name}` has no program `{name}`; it has: {}",
            programs.join(", ")
        ));
    };
    Ok(environment.command(&environment.bin().join(program)))
}

/// `package`'s program `program`, for a package with several.
pub fn program_of(model: &Model, package: &str, program: &str) -> Result<Command, String> {
    let environment = Environment::build(model, &[package.to_owned()], None)?;
    if !environment.programs().iter().any(|name| name == program) {
        return Err(format!("`{package}` has no program `{program}`"));
    }
    Ok(environment.command(&environment.bin().join(program)))
}

/// Where `program` is on the `PATH`, when it's there.
pub fn installed(program: &str) -> Option<PathBuf> {
    inherited_path()
        .into_iter()
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
}

/// Starts the user's shell, or runs `command`, with `packages` first on the `PATH`, in place of
/// this process. In the project at `project`, it has the project's packages, scripts and
/// variables too, and the shell says what they hide from the home.
pub fn shell(
    model: Model,
    packages: &[String],
    project: Option<&Path>,
    command: &[String],
) -> Result<ExitCode, String> {
    let lookup = in_project(project);
    let state = project
        .map(crate::environment::made_state_dir)
        .transpose()?;
    let shell_scripts = state
        .as_ref()
        .map(|s| s.join(crate::environment::SHELL_SCRIPTS));
    let (mut wanted, variables, scripts): (Vec<String>, _, _) =
        match project.zip(shell_scripts.as_deref()) {
            Some((dir, to)) => {
                let scripts = crate::environment::write_scripts(to, &model)?;
                crate::environment::forget_failure(dir);
                (
                    model.packages.iter().cloned().collect(),
                    project::variables(&model, &lookup),
                    scripts,
                )
            }
            None => (Vec::new(), Vec::new(), Vec::new()),
        };
    wanted.extend(
        packages
            .iter()
            .filter(|p| !wanted.contains(p))
            .cloned()
            .collect::<Vec<_>>(),
    );
    if wanted.is_empty() && scripts.is_empty() {
        return Err("name the packages the shell should have".into());
    }
    let kept = state.map(|state| state.join("shell"));
    let environment = Environment::build(&model, &wanted, kept.as_deref())?;
    let inherited = inherited_path();
    if let Some(link) = kept.as_deref().filter(|_| command.is_empty()) {
        keep(&environment.path, link);
        let shadowed = project::shadows(
            &environment.bin(),
            &environment.programs(),
            &variables,
            &inherited,
            &lookup,
        );
        if !shadowed.is_empty() {
            eprintln!("  hides {} from your home", shadowed.join(", "));
        }
    }
    let mut first = Vec::new();
    if let Some(to) = shell_scripts.filter(|_| !scripts.is_empty()) {
        first.push(to);
    }
    first.push(environment.bin());
    let path = path_with(&first, &inherited)?;
    let mut run = match command.split_first() {
        Some((program, args)) => {
            let mut run = environment.command(Path::new(program));
            run.args(args);
            run
        }
        None => {
            let shell = std::env::var_os("SHELL").unwrap_or_else(|| "bash".into());
            let mut has = environment.packages.clone();
            has.extend(scripts.iter().map(|s| format!("{s} (script)")));
            eprintln!("a shell with {}; exit to leave", has.join(", "));
            let mut run = environment.command(Path::new(&shell));
            run.env("WRATH_SHELL", environment.packages.join(" "));
            run
        }
    };
    if let Some(dir) = project {
        run.env("WRATH_PROJECT", dir);
    }
    Err(exec(
        run.envs(variables)
            .env("PATH", path)
            .env("XDG_DATA_DIRS", environment.data_dirs()?),
    ))
}

/// Runs the services of the project at `project` with process-compose, in place of this process,
/// with the project's packages and variables, until you stop them.
pub fn up(model: Model, project: &Path) -> Result<ExitCode, String> {
    let compose = project::compose(&model)
        .ok_or("the project has no services; add them under `[services]`")?;
    let state = crate::environment::made_state_dir(project)?;
    let file = state.join("process-compose.yaml");
    whole::draft::write(&file, compose).map_err(|e| format!("{}: {e}", file.display()))?;
    let variables = project::variables(&model, in_project(Some(project)));
    let mut wanted: Vec<String> = model.packages.iter().cloned().collect();
    wanted.push(PROCESS_COMPOSE.to_owned());
    let link = state.join("up");
    let environment = Environment::build(&model, &wanted, Some(&link))?;
    keep(&environment.path, &link);
    let bin = environment.bin();
    let path = path_with(std::slice::from_ref(&bin), &inherited_path())?;
    Err(exec(
        environment
            .command(&bin.join(PROCESS_COMPOSE))
            .args(["up", "--config"])
            .arg(&file)
            .envs(variables)
            .env("PATH", path)
            .env("XDG_DATA_DIRS", environment.data_dirs()?),
    ))
}

/// Runs `generator` in `dir`, where it writes the secrets it makes, with a `PATH` of only the
/// packages it uses.
pub(crate) fn generator(generator: &Generator, model: &Model, dir: &Path) -> Result<(), String> {
    let uses: Vec<String> = generator.uses.iter().cloned().collect();
    let environment = Environment::build(model, &uses, None)?;
    let write = |name: &str, text: &str| {
        let path = dir.join(name);
        whole::draft::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok::<_, String>(path)
    };
    let script = write(".generate", &generator.text)?;
    let input = write(".input.json", &wrath_eval::formats::json(&generator.input)?)?;
    let set = |name: &str, value: &Path| {
        let mut set = OsString::from(format!("{name}="));
        set.push(value);
        set
    };
    // The script's interpreter is named here, since the directory may not let programs run. And
    // `env` sets the PATH, since it would otherwise be where this process looks for bwrap.
    let interpreter = generator.text.lines().next().unwrap_or_default();
    let status = environment
        .command(Path::new("/usr/bin/env"))
        .arg(set("PATH", &environment.bin()))
        .arg(set("WRATH_INPUT", &input))
        .args(interpreter.trim_start_matches("#!").split_whitespace())
        .arg(&script)
        .current_dir(dir)
        .status()
        .map_err(|e| format!("cannot run what makes the secrets: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "what makes the secrets failed ({status}), so none were kept"
        ))
    }
}

/// What runs a project's services.
const PROCESS_COMPOSE: &str = "process-compose";

/// What `$NAME` in a project's variables reads: this process's environment, and
/// `$WRATH_PROJECT`, the project's directory, so a path beside it is right from any directory in
/// it.
fn in_project(project: Option<&Path>) -> impl Fn(&str) -> Option<String> {
    let project = project.map(|dir| dir.display().to_string());
    move |name| match (name, &project) {
        ("WRATH_PROJECT", Some(dir)) => Some(dir.clone()),
        _ => std::env::var(name).ok(),
    }
}

/// The `PATH` this process inherited.
fn inherited_path() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .collect()
}

/// A `PATH` with `first` first, then `inherited`.
fn path_with(first: &[PathBuf], inherited: &[PathBuf]) -> Result<OsString, String> {
    std::env::join_paths(first.iter().chain(inherited)).map_err(|e| format!("cannot set PATH: {e}"))
}

/// An `XDG_DATA_DIRS` with `shares` first, then `inherited`, or where nothing is inherited the
/// directories the specification says to use then.
fn data_dirs(shares: &[PathBuf], inherited: Option<OsString>) -> Result<OsString, String> {
    let inherited = inherited
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::env::join_paths(
        shares
            .iter()
            .cloned()
            .chain(std::env::split_paths(&inherited)),
    )
    .map_err(|e| format!("cannot set XDG_DATA_DIRS: {e}"))
}

pub fn exec(command: &mut Command) -> String {
    let program = command.get_program().to_string_lossy().into_owned();
    format!("cannot run {program}: {}", command.exec())
}

/// Packages built from a set's recipes, as named, with where each is.
pub struct Built {
    /// Each package's name in its set, in the order asked for.
    pub packages: Vec<String>,
    /// Each package's main output, in the same order.
    pub paths: Vec<wrath_build::store::StorePath>,
    /// The store they were built into, on this machine.
    pub store: PathBuf,
    /// Where they came from, as `grapes 1d06008, 2026-10-30`.
    pub from: String,
}

/// Builds `references`, such as `jq` or `github:acme/set/1d06008#jq`, from their set's recipes,
/// or has the machine's agent fetch or build them when this command can't write the machine's
/// store. On a machine the set is recorded, so `clean` keeps it while it's used and while `keep`
/// links to it.
pub fn built(model: &Model, references: &[String], keep: Option<&Path>) -> Result<Built, String> {
    let pinned = machine_pinned(model, references);
    let references = pinned.as_deref().unwrap_or(references);
    if through_agent() {
        let (origin, packages) = origins(model, references)?;
        let paths = crate::agent::provide_through(Path::new(AGENT_SOCKET), references, keep)?;
        return Ok(Built {
            packages,
            paths,
            store: PathBuf::from(STORE),
            from: match origin {
                Origin::Grapes => describe(model),
                Origin::Set { url, .. } => url,
            },
        });
    }
    let uid = rustix::process::geteuid().as_raw();
    built_for(model, references, uid, keep)
}

/// `references` with bare names from the grapes `wrath setup` pinned, when nothing else says
/// which grapes: no running system, project or `--source grapes=DIR`.
fn machine_pinned(model: &Model, references: &[String]) -> Option<Vec<String>> {
    if model.sources.contains_key(crate::places::GRAPES_SOURCE) || crate::places::given() {
        return None;
    }
    let (url, rev) = crate::setup::machine_grapes(Path::new("/"))?;
    Some(pinned_references(&url, &rev, references))
}

/// `references` with each bare name from the set at `url` as it was at `rev`.
pub(crate) fn pinned_references(url: &str, rev: &str, references: &[String]) -> Vec<String> {
    references
        .iter()
        .map(|reference| {
            if reference.contains('#') {
                reference.clone()
            } else {
                format!("{url}/{rev}#{reference}")
            }
        })
        .collect()
}

/// Whether this command asks the machine's agent for what goes in the store, which it can't write.
pub fn through_agent() -> bool {
    let work = crate::places::work();
    crate::generations::in_machine_store(&work)
        && rustix::fs::access(&work, rustix::fs::Access::WRITE_OK).is_err()
}

/// Where people on a machine ask its agent for packages.
pub const AGENT_SOCKET: &str = "/run/wrath-agent-local.sock";

/// `wrath provide`: fetches or builds `references` into the machine's store for `uid`, as the
/// agent asks, and prints where each is as JSON, by reference. With `fetch_only`, what no cache
/// has is an error. A repository is fetched with no GitHub token: the machine's must never read
/// one for someone else.
pub fn provide(
    model: &Model,
    references: &[String],
    uid: u32,
    keep: Option<&Path>,
    fetch_only: bool,
) -> Result<ExitCode, String> {
    if fetch_only {
        wrath_build::chain::fetch_only();
    }
    crate::trees::without_token();
    // The running system's grapes is read as it is, like any pinned set.
    wrath_build::chain::read_only_locks();
    let built = built_for(model, references, uid, keep)?;
    let paths: serde_json::Map<String, serde_json::Value> = references
        .iter()
        .zip(&built.paths)
        .map(|(reference, path)| (reference.clone(), format!("{STORE}/{}", path.hash()).into()))
        .collect();
    println!("{}", serde_json::Value::Object(paths));
    Ok(ExitCode::SUCCESS)
}

/// [`built`], here, with the set recorded for `uid` on a machine.
fn built_for(
    model: &Model,
    references: &[String],
    uid: u32,
    keep: Option<&Path>,
) -> Result<Built, String> {
    let (origin, packages) = origins(model, references)?;
    let (repository, from) = match origin {
        Origin::Grapes => {
            let grapes = crate::places::grapes()?;
            let repository = grapes
                .canonicalize()
                .map_err(|e| format!("cannot find the recipes in {}: {e}", grapes.display()))?;
            (repository, describe(model))
        }
        Origin::Set { url, pin } => crate::places::other_set(&url, pin.as_ref())?,
    };
    let work = crate::places::work();
    let names: Vec<&str> = packages.iter().map(String::as_str).collect();
    let paths = wrath_build::graph::packages(&repository, &work, &names)?;
    crate::cache::say_fetched();
    if crate::generations::in_machine_store(&work) {
        let name = crate::roots::set_name(references);
        crate::roots::record(Path::new("/"), uid, &name, &paths, keep)?;
    }
    Ok(Built {
        packages,
        paths,
        store: work.join("store"),
        from,
    })
}

/// Where packages are when programs run: their links point into it.
const STORE: &str = wrath_build::store::STORE_DIR;

/// The packages' programs, linked into one directory.
pub(crate) struct Environment {
    path: PathBuf,
    /// The store the packages were built into, on this machine.
    store: PathBuf,
    /// Each package's name, in the order asked for.
    packages: Vec<String>,
    /// The `share` directories of the packages that have one, in the same order, where programs
    /// see them.
    pub(crate) shares: Vec<PathBuf>,
}

impl Environment {
    /// Builds `references` from wrath's recipes and links their programs into a directory under
    /// the user's cache, one for each set of builds, which `keep` will link to. A directory is
    /// never changed once made, so a shell using it keeps working while another is built.
    pub(crate) fn build(
        model: &Model,
        references: &[String],
        keep: Option<&Path>,
    ) -> Result<Self, String> {
        if references.is_empty() {
            return Ok(Self {
                path: environment_dir(&[], &[])?,
                store: PathBuf::from(STORE),
                packages: Vec::new(),
                shares: Vec::new(),
            });
        }
        let Built {
            packages,
            paths,
            store,
            from,
        } = built(model, references, keep)?;
        let path = environment_dir(references, &paths)?;
        if !path.exists() {
            link_programs(&path, &store, &paths)?;
        }
        for name in &packages {
            eprintln!("{name} from {from}");
        }
        let shares = paths
            .iter()
            .filter(|built| store.join(built.hash()).join("share").is_dir())
            .map(|built| Path::new(STORE).join(built.hash()).join("share"))
            .collect();
        Ok(Self {
            path,
            store,
            packages,
            shares,
        })
    }

    pub(crate) fn bin(&self) -> PathBuf {
        self.path.join("bin")
    }

    /// `XDG_DATA_DIRS` with the packages' data first, so what reads it, like the VM harness
    /// looking for UEFI firmware, finds it.
    fn data_dirs(&self) -> Result<OsString, String> {
        data_dirs(&self.shares, std::env::var_os("XDG_DATA_DIRS"))
    }

    fn programs(&self) -> Vec<String> {
        let mut programs: Vec<String> = std::fs::read_dir(self.bin())
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        programs.sort();
        programs
    }

    /// A command that runs `program` with the store at `/wrath/store`. Where the packages were
    /// built into another directory, as in a checkout, it runs in a mount namespace with that
    /// directory at `/wrath/store`, the way builds see it.
    fn command(&self, program: &Path) -> Command {
        if self.in_place() {
            return Command::new(program);
        }
        let mut command = Command::new("bwrap");
        command
            .args(namespace_args(&self.store))
            .arg("--")
            .arg(program);
        command
    }

    /// Whether the packages are where their links point, at `/wrath/store`, so programs run
    /// without a namespace, as with no packages at all.
    pub(crate) fn in_place(&self) -> bool {
        let here = Path::new(STORE).canonicalize().ok();
        self.packages.is_empty() || here.is_some() && here == self.store.canonicalize().ok()
    }
}

/// What to pass `bwrap` to run with this machine's directories and `store` at `/wrath/store`. `/`
/// can't take a new directory, so the root is built from its entries.
fn namespace_args(store: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir("/")
        .map(|entries| entries.flatten().collect())
        .unwrap_or_default();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if path == Path::new(STORE) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            if let Ok(target) = std::fs::read_link(&path) {
                args.extend(["--symlink".into(), target.into(), path.into()]);
            }
        } else if kind.is_dir() {
            args.extend(["--dev-bind".into(), path.clone().into(), path.into()]);
        }
    }
    args.extend([
        OsStr::new("--dev-bind").into(),
        store.into(),
        OsStr::new(STORE).into(),
        OsStr::new("--die-with-parent").into(),
    ]);
    args
}

/// Where packages come from, as `grapes 1d06008, 2026-10-30` or `a checkout of grapes`.
pub fn describe(model: &Model) -> String {
    match model.sources.get(crate::places::GRAPES_SOURCE) {
        Some(source) if source.is_locked() => {
            let rev = source.rev.as_deref().map(|rev| &rev[..rev.len().min(7)]);
            let details: Vec<&str> = [rev, source.date.as_deref()]
                .into_iter()
                .flatten()
                .collect();
            match details.as_slice() {
                [] => "grapes, as the lock pins it".to_owned(),
                _ => format!("grapes {}", details.join(", ")),
            }
        }
        _ => "a checkout of grapes".to_owned(),
    }
}

/// Links the programs of `paths`, built into `store`, into `path`'s `bin`, made aside and moved
/// into place so nothing sees it half made.
fn link_programs(
    path: &Path,
    store: &Path,
    paths: &[wrath_build::store::StorePath],
) -> Result<(), String> {
    let partial = path.with_extension(format!("partial-{}", std::process::id()));
    let error = |at: &Path, e: std::io::Error| format!("{}: {e}", at.display());
    if partial.exists() {
        std::fs::remove_dir_all(&partial).map_err(|e| error(&partial, e))?;
    }
    let bin = partial.join("bin");
    std::fs::create_dir_all(&bin).map_err(|e| error(&bin, e))?;
    for built in paths {
        for dir in ["bin", "sbin"] {
            let Ok(entries) = std::fs::read_dir(store.join(built.hash()).join(dir)) else {
                continue;
            };
            for program in entries.flatten().map(|entry| entry.file_name()) {
                let link = bin.join(&program);
                if link.symlink_metadata().is_ok() {
                    continue;
                }
                let target = Path::new(STORE).join(built.hash()).join(dir).join(&program);
                std::os::unix::fs::symlink(&target, &link).map_err(|e| error(&link, e))?;
            }
        }
    }
    match whole::tree(&partial, path) {
        // Another made the same one meanwhile.
        Err(_) if path.exists() => {
            std::fs::remove_dir_all(&partial).map_err(|e| error(&partial, e))
        }
        done => done.map_err(|e| error(path, e)),
    }
}

/// The directory for the environment of `names` built as `paths`, under the user's cache.
fn environment_dir(
    names: &[String],
    paths: &[wrath_build::store::StorePath],
) -> Result<PathBuf, String> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cache")))
        .ok_or("neither XDG_CACHE_HOME nor HOME is set, so there's nowhere to keep it")?;
    let builds: Vec<&str> = paths.iter().map(|p| p.hash()).collect();
    let builds = blake3::hash(builds.join(" ").as_bytes()).to_hex();
    Ok(cache.join(crate::roots::ENVIRONMENTS).join(format!(
        "{}-{}",
        crate::roots::set_name(names),
        &builds[..8]
    )))
}

/// Links `link` to the environment at `path`, so a project shows what its shell has. Failing to
/// doesn't stop it running.
fn keep(path: &Path, link: &Path) {
    let kept = link
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| match std::fs::remove_file(link) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => std::os::unix::fs::symlink(path, link),
        });
    if let Err(message) = kept {
        crate::style::warning(&format!("cannot link {}: {message}", link.display()));
    }
}

/// The set a package comes from.
#[derive(Clone, Debug, PartialEq)]
enum Origin {
    /// The grapes the configuration builds on.
    Grapes,
    /// Another set: a source the configuration declares, at the version its lock pins, or a URL
    /// such as `github:acme/set/1d06008`, at the commit it names or else its newest.
    Set {
        url: String,
        pin: Option<wrath_model::Source>,
    },
}

/// Where a package the command line names comes from, and its name there: `jq` and `wrath#jq`
/// from grapes, `acme#jq` from the source the configuration calls `acme`, `github:acme/set#jq`
/// from that repository.
fn origin(model: &Model, reference: &str) -> Result<(Origin, String), String> {
    let (source, attribute) = package_source(reference);
    let name = attribute.to_owned();
    if source == WRATH_SOURCE || source == crate::places::GRAPES_SOURCE {
        return Ok((Origin::Grapes, name));
    }
    if let Some(declared) = model.sources.get(source) {
        let pin = declared.is_locked().then(|| declared.clone());
        let url = declared.url.clone();
        return Ok((Origin::Set { url, pin }, name));
    }
    if source.contains(':') {
        let url = source.to_owned();
        return Ok((Origin::Set { url, pin: None }, name));
    }
    let known = model.sources.keys().map(String::as_str);
    Err(no_such_source(source, attribute, known))
}

/// The one set `references` come from, and each one's name there. A command builds from one set
/// at a time, since each set brings its own seed.
fn origins(model: &Model, references: &[String]) -> Result<(Origin, Vec<String>), String> {
    let mut found: Option<(Origin, &str)> = None;
    let mut names = Vec::with_capacity(references.len());
    for reference in references {
        let (origin, name) = self::origin(model, reference)?;
        match &found {
            Some((first, from)) if *first != origin => {
                return Err(format!(
                    "`{from}` and `{reference}` come from different sets; ask for packages from \
                     one set at a time"
                ));
            }
            Some(_) => {}
            None => found = Some((origin, reference)),
        }
        names.push(name);
    }
    let (origin, _) = found.ok_or("name the packages")?;
    Ok((origin, names))
}

/// The error for a package from `source`, which isn't one of the `declared` sources or a URL.
pub(crate) fn no_such_source<'a>(
    source: &str,
    attribute: &str,
    declared: impl Iterator<Item = &'a str>,
) -> String {
    let mut known: Vec<&str> = declared.collect();
    if !known.contains(&WRATH_SOURCE) {
        known.insert(0, WRATH_SOURCE);
    }
    format!(
        "there's no source `{source}`; the configuration has {}, or give a URL such as \
         `github:owner/repo#{attribute}`",
        known.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use wrath_model::Source;

    #[test]
    fn a_project_names_its_directory_and_nothing_else_changes() {
        let lookup = in_project(Some(Path::new("/src/app")));
        assert_eq!(lookup("WRATH_PROJECT").as_deref(), Some("/src/app"));
        assert_eq!(lookup("HOME"), std::env::var("HOME").ok());
        assert_eq!(
            in_project(None)("WRATH_PROJECT"),
            std::env::var("WRATH_PROJECT").ok()
        );
    }

    #[test]
    fn the_packages_data_comes_before_what_the_shell_inherits() {
        let shares = [PathBuf::from("/wrath/store/abc/share")];
        let dirs = |inherited: Option<&str>| {
            data_dirs(&shares, inherited.map(OsString::from))
                .unwrap()
                .into_string()
                .unwrap()
        };
        assert_eq!(
            dirs(Some("/run/current-system/share")),
            "/wrath/store/abc/share:/run/current-system/share"
        );
        assert_eq!(
            dirs(None),
            "/wrath/store/abc/share:/usr/local/share:/usr/share"
        );
        assert_eq!(
            dirs(Some("")),
            "/wrath/store/abc/share:/usr/local/share:/usr/share"
        );
    }

    fn with_acme() -> Model {
        let mut model = Model::default();
        model
            .sources
            .insert("acme".into(), Source::follow("github:acme/recipes"));
        model
    }

    #[test]
    fn packages_come_from_grapes_a_declared_source_or_a_url() {
        let mut model = with_acme();
        let grapes = |name: &str| Ok((Origin::Grapes, name.to_owned()));
        assert_eq!(origin(&model, "jq"), grapes("jq"));
        assert_eq!(origin(&model, "wrath#jq"), grapes("jq"));
        assert_eq!(origin(&model, "grapes#jq"), grapes("jq"));
        let set = |url: &str, pin: Option<Source>| Origin::Set {
            url: url.to_owned(),
            pin,
        };
        assert_eq!(
            origin(&model, "acme#jq"),
            Ok((set("github:acme/recipes", None), "jq".to_owned()))
        );
        assert_eq!(
            origin(&model, "github:wrath-os/grapes/1d06008#helm"),
            Ok((
                set("github:wrath-os/grapes/1d06008", None),
                "helm".to_owned()
            ))
        );
        // A declared source the lock pins is built at that version.
        let pinned = Source {
            url: "github:acme/recipes".into(),
            rev: Some("abc".into()),
            hash: "sha256-x".into(),
            date: None,
        };
        model.sources.insert("acme".into(), pinned.clone());
        let (origin, _) = origin(&model, "acme#jq").unwrap();
        assert_eq!(origin, set("github:acme/recipes", Some(pinned)));
    }

    #[test]
    fn a_command_builds_from_one_set() {
        let model = with_acme();
        let refs = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let (origin, names) = origins(&model, &refs(&["jq", "wrath#ripgrep"])).unwrap();
        assert_eq!((origin, names), (Origin::Grapes, refs(&["jq", "ripgrep"])));
        assert_eq!(
            origins(&model, &refs(&["jq", "acme#fd"])).unwrap_err(),
            "`jq` and `acme#fd` come from different sets; ask for packages from one set at a time"
        );
    }

    #[test]
    fn unknown_sources_are_refused_and_a_line_is_a_name() {
        let model = with_acme();
        assert_eq!(
            origin(&model, "acem#jq").unwrap_err(),
            "there's no source `acem`; the configuration has wrath, acme, or give a URL such \
             as `github:owner/repo#jq`"
        );
        assert_eq!(
            origin(&model, "node@22").unwrap(),
            (Origin::Grapes, "node@22".to_owned())
        );
    }

    #[test]
    fn packages_say_which_grapes_they_come_from() {
        let mut model = Model::default();
        assert_eq!(describe(&model), "a checkout of grapes");
        model.sources.insert(
            crate::places::GRAPES_SOURCE.into(),
            Source {
                url: crate::places::GRAPES_URL.into(),
                rev: Some("1d060086d60c".into()),
                hash: "sha256-abc".into(),
                date: Some("2026-10-30".into()),
            },
        );
        assert_eq!(describe(&model), "grapes 1d06008, 2026-10-30");
    }

    #[test]
    fn the_store_is_mounted_where_programs_expect_it() {
        let args: Vec<String> = namespace_args(Path::new("/srv/work/store"))
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let at = args
            .iter()
            .position(|arg| arg == "/srv/work/store")
            .unwrap();
        assert_eq!(args[at - 1], "--dev-bind");
        assert_eq!(args[at + 1], "/wrath/store");
        assert!(args.windows(3).any(|w| w == ["--dev-bind", "/tmp", "/tmp"]));
    }
}
