//! Building a chain of packages from recipes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use wrath_starlark::style::{self, Style};

use memchr::memmem;
use serde::Deserialize;
use sha2::Digest as _;

use crate::memo::{self, Memo};
use crate::process::run as run_host;
use crate::requires;
use crate::sandbox::{self, Identity, Limits, Status, Step, View};
use crate::seed;
use crate::split;
use crate::store::{self, Lab, StorePath, sha256_of, with_path};
use crate::untrusted;
use crate::view;
use crate::whole;

/// A part of every non-boot package's key, and its build's environment as `WRATH_ARM`, left from
/// when packages were built several ways side by side. It says nothing the scope doesn't, but
/// taking it out of either changes every key and so rebuilds everything: it goes with the next
/// rebuild of everything.
const ARM: &str = "f";

/// What boot packages have in their keys in its place, kept for the same reason.
const BOOT_ARM: &str = "boot";

/// Where build logs go.
pub(crate) fn logs_dir(lab: &Lab) -> PathBuf {
    lab.work.join("logs")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Boot,
    Tool,
    Runtime,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum DepSpec {
    Id(String),
    Full {
        id: String,
        #[serde(default = "yes")]
        view: bool,
        #[serde(default = "yes")]
        rpath: bool,
        skip: Option<String>,
        #[serde(default)]
        propagate: Propagate,
        #[serde(default)]
        exclude: Vec<String>,
    },
}

/// What a package builds with besides its `deps`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Toolchain {
    /// The final compilers, C library and binutils, and the core tools: coreutils, sed, make,
    /// bash and the rest, as almost every package wants.
    #[default]
    Full,
    /// The compilers, C library and binutils alone, for what the core tools are built from.
    Compilers,
    /// The seed alone, for the packages the toolchain itself is built from.
    Seed,
}

/// What of a dependency's requirements a dependent's view takes (decision 0019).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Propagate {
    #[default]
    All,
    Public,
    None,
}

fn yes() -> bool {
    true
}

/// A dependency as a package asks for it.
#[derive(Debug, Clone)]
struct Dep {
    id: String,
    view: bool,
    rpath: bool,
    skip: Vec<String>,
    propagate: Propagate,
    exclude: Vec<String>,
}

/// What of the seed is left in a view once a new compiler and libc take over.
const SEED_COMPILERS: &[&str] = &[
    "bin/gcc",
    "bin/g++",
    "bin/cpp",
    "bin/ld",
    "bin/as",
    "bin/ar",
    "bin/nm",
    "bin/ranlib",
    "bin/strip",
    "bin/objdump",
    "bin/readelf",
    "lib",
    "include",
    "libexec",
];

/// The seed's binutils, for a package that needs a tool the seed doesn't have.
const SEED_BINUTILS: &[&str] = &[
    "bin/ld",
    "bin/as",
    "bin/ar",
    "bin/nm",
    "bin/ranlib",
    "bin/strip",
    "bin/objdump",
    "bin/readelf",
    "lib/bfd-plugins",
    "lib/libbfd.la",
    "lib/libctf.la",
    "lib/libctf-nobfd.la",
    "lib/libopcodes.la",
    "lib/libsframe.la",
];

impl DepSpec {
    fn resolve(&self) -> Result<Dep, String> {
        let (id, view, rpath, skip, propagate, exclude) = match self {
            Self::Id(id) => (id, true, true, &None, Propagate::All, &[][..]),
            Self::Full {
                id,
                view,
                rpath,
                skip,
                propagate,
                exclude,
            } => (id, *view, *rpath, skip, *propagate, exclude.as_slice()),
        };
        let skip = match skip.as_deref() {
            None => Vec::new(),
            Some("compilers") => SEED_COMPILERS.iter().map(|p| (*p).to_owned()).collect(),
            Some("binutils") => SEED_BINUTILS.iter().map(|p| (*p).to_owned()).collect(),
            Some(other) => return Err(format!("`{id}`: nothing is called skip = `{other}`")),
        };
        Ok(Dep {
            id: id.clone(),
            view: view && id != "wrapper",
            rpath: rpath && id != "wrapper",
            skip,
            propagate,
            exclude: exclude.to_vec(),
        })
    }
}

/// An option a recipe's script reads, with what a build that doesn't set it gets.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecipeOption {
    #[serde(rename = "type")]
    kind: OptionKind,
    default: serde_json::Value,
    /// What it does, for whoever sets it.
    #[allow(dead_code)]
    doc: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum OptionKind {
    Bool,
    Str,
    Int,
    List,
}

impl OptionKind {
    /// Why `value` isn't one of these, if it isn't.
    fn refuse(self, value: &serde_json::Value) -> Option<&'static str> {
        use serde_json::Value;
        match (self, value) {
            (Self::Bool, Value::Bool(_)) | (Self::Str, Value::String(_)) => None,
            (Self::Int, Value::Number(n)) if n.is_i64() => None,
            (Self::List, Value::Array(items)) if items.iter().all(Value::is_string) => None,
            (Self::List, Value::Array(_)) => Some("a list of text"),
            (Self::Bool, _) => Some("true or false"),
            (Self::Str, _) => Some("text"),
            (Self::Int, _) => Some("a whole number"),
            (Self::List, _) => Some("a list"),
        }
    }
}

/// A version a recipe stays below, and why, such as
/// `hold = { below = "1.58", reason = "needs glib 2.88" }`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Hold {
    pub(crate) below: String,
    pub(crate) reason: String,
}

/// A file a package's tool makes from what every package of a generation has under `from`, by
/// running `run`, a program in the package and its arguments (decision 0020).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    pub from: String,
    pub run: String,
}

/// A variable a package reads to find other packages' files, such as Python's `PYTHONPATH` with
/// `files = ["site"]`: in a build that has the package among its dependencies, it lists each
/// dependency's directories of `files` that are there, in order, between `separator`s.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchPath {
    pub variable: String,
    pub files: Vec<String>,
    #[serde(default = "colon")]
    pub separator: String,
}

fn colon() -> String {
    ":".to_owned()
}

/// The search path variables a build with `deps` gets: those every dependency in its view
/// declares, each listing the directories of its `files` among the dependencies' outputs, by
/// where they are inside the sandbox. `declared` gives a dependency's declarations, and `has`
/// whether a directory is in an output. A variable nothing lists is left out.
fn search_path_values(
    deps: &[(&str, Vec<StorePath>)],
    declared: impl Fn(&str) -> Vec<SearchPath>,
    has: impl Fn(&StorePath, &str) -> bool,
) -> BTreeMap<String, String> {
    let mut values: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    for (id, _) in deps {
        for search in declared(id) {
            let (_, listed) = values
                .entry(search.variable.clone())
                .or_insert_with(|| (search.separator.clone(), Vec::new()));
            for (_, outputs) in deps {
                for output in outputs {
                    for file in &search.files {
                        let dir = format!("{}/{file}", output.inside());
                        if has(output, file) && !listed.contains(&dir) {
                            listed.push(dir);
                        }
                    }
                }
            }
        }
    }
    values
        .into_iter()
        .filter(|(_, (_, listed))| !listed.is_empty())
        .map(|(variable, (separator, listed))| (variable, listed.join(&separator)))
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    pub(crate) url: String,
    into: Option<String>,
    /// For a `tree:` source, a directory relative to the repository: what in it to take.
    #[serde(default)]
    include: Vec<String>,
    /// The hash the file must have, when the recipe knows it, such as a crate's from a
    /// `Cargo.lock`. Otherwise its recipe's lock pins it.
    sha256: Option<String>,
    /// A hash in subresource integrity form, `sha512-<base64>`, as npm's locks give one. The
    /// first fetch checks it, and the recipe's lock then pins the file's SHA-256.
    integrity: Option<String>,
    /// Put the file in place at `into` as it is, instead of unpacking it.
    #[serde(default)]
    file: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Package {
    pub(crate) id: String,
    /// The version it builds, which store paths carry in their names and source URLs can use as
    /// `{version}`.
    #[serde(default)]
    pub(crate) version: Option<String>,
    /// What it is, in a line, which `wrath search` finds it by.
    #[serde(default)]
    pub(crate) description: Option<String>,
    /// Where its project is on the web.
    #[serde(default)]
    pub(crate) homepage: Option<String>,
    scope: Scope,
    /// What it builds with besides `deps`: the toolchain and the core tools unless it says less.
    #[serde(default)]
    toolchain: Toolchain,
    /// One output, for a package that finds its own files relative to a library at run time,
    /// which no scan of its files can see.
    #[serde(default)]
    pub(crate) whole: bool,
    /// What it builds with, by id, after its toolchain: exactly what the build sees.
    #[serde(default)]
    deps: Vec<DepSpec>,
    /// Packages it brings into its dependents' views that no `.pc` file of its names.
    #[serde(default)]
    propagates: Vec<String>,
    /// Whether what its `.pc` files require privately comes into its dependents' views too.
    #[serde(default = "yes")]
    propagate_private: bool,
    /// What its tools make from what a generation's packages share.
    #[serde(default)]
    indexes: Vec<Index>,
    /// The variables it reads to find files of other packages, which every build that has it
    /// among its dependencies gets, listing those directories of its dependencies.
    #[serde(default)]
    search_paths: Vec<SearchPath>,
    /// How its project names each target, such as `{ x86_64 = "amd64" }` for Go, which sources
    /// say as `{arch_name}` and scripts read as `$WRATH_ARCH_NAME`. Without it, our own name.
    #[serde(default)]
    arch_names: BTreeMap<String, String>,
    /// Whether its licence lets a cache hand it on. Without that, as for a program its maker
    /// only lets people download from them, each machine fetches and builds it itself.
    #[serde(default = "yes")]
    pub(crate) redistribute: bool,
    /// The release series it stays on, such as `3.` for GTK 3, which update checks keep to.
    #[serde(default)]
    pub(crate) track: Option<String>,
    /// Whether it's the default of the lines of its package in its file, when the newest isn't.
    #[serde(default)]
    default: bool,
    /// A version it can't move to yet, and why, which update checks stop below.
    #[serde(default)]
    pub(crate) hold: Option<Hold>,
    /// Packages it needs at run time without referring to them, such as data it reads by name,
    /// written into it so the reference scan finds them (decision 0021).
    #[serde(default)]
    pub(crate) runtime_deps: Vec<String>,
    /// Programs from its `runtime_deps` that its own programs run by name, such as `file`, or
    /// `gzip/zcat` and `gzip/*` for one or all of a package's: each of its programs finds those
    /// first on its `PATH`, and nothing else of theirs.
    #[serde(default)]
    runs: Vec<String>,
    #[serde(default)]
    pub(crate) sources: Vec<Source>,
    #[serde(default)]
    pub(crate) files: Vec<String>,
    /// What a build can set, which its script reads as `OPTION_<name>`, by name.
    #[serde(default)]
    options: BTreeMap<String, RecipeOption>,
    /// The build style that makes its script, when it has none, and the options it gives it: a
    /// table named after the style, such as `[package.cargo]`, empty when it gives none. Without
    /// one, the files at the top of its first source pick the style (decision 0025). Any other
    /// field is an error when the recipe loads.
    #[serde(flatten)]
    style_options: BTreeMap<String, toml::Value>,
    /// Whether a style makes its script, decided when it loads.
    #[serde(skip)]
    styled: bool,
    /// The style that made its script, and the recipe as it was before, which a build that sets
    /// the style's options is styled from again.
    #[serde(skip)]
    style: Option<String>,
    #[serde(skip)]
    unstyled: Option<Box<Package>>,
    /// What its lock records its style made, read with it.
    #[serde(skip)]
    made: Option<Made>,
    /// The digest of what its style made, once it's styled or planned from its lock.
    #[serde(skip)]
    record: Option<String>,
    /// Planned from what its lock records, without its style's script: styled when it builds.
    #[serde(skip)]
    planned: bool,
    /// Where it was read from.
    #[serde(skip)]
    pub(crate) origin: Origin,
    #[serde(default)]
    script: String,
    #[serde(default = "yes")]
    wrap: bool,
    /// How long the build may go without printing anything, such as `3h`, for one that works
    /// quietly for longer than an hour.
    #[serde(default)]
    silent_for: Option<String>,
    /// Commands to run from the final location, with paths relative to the package.
    #[serde(default)]
    pub(crate) smoke: Vec<String>,
    /// Builds the tests, in the view, for tests that need a compiler.
    #[serde(default)]
    pub(crate) check_build: Option<String>,
    #[serde(default)]
    pub(crate) check: Option<String>,
    /// The package's tests compile as they run, so they need a whole view.
    #[serde(default)]
    pub(crate) check_in_view: bool,
    /// Tools only the tests use, which don't count towards what the package is built from.
    #[serde(default)]
    pub(crate) check_deps: Vec<String>,
}

/// The compilers and the C library a package builds on, after the seed.
const COMPILERS: [&str; 4] = ["gcc", "binutils", "glibc", "linux-headers"];

/// The tools that replace the seed's, for the packages built after them.
const CORE_TOOLS: [&str; 11] = [
    "coreutils",
    "sed",
    "grep",
    "gawk",
    "findutils",
    "diffutils",
    "patch",
    "make",
    "tar",
    "gzip",
    "bash",
];

/// The packages every build after the toolchain sees, whatever its recipe lists.
pub(crate) fn seen_by_every_build() -> impl Iterator<Item = &'static str> {
    COMPILERS.into_iter().chain(CORE_TOOLS)
}

impl Package {
    /// Whether its style ran as it loaded, its lock beside it not recording what the style makes.
    pub(crate) fn restyled_now(&self) -> bool {
        self.style.is_some() && !self.planned && !self.built_from_a_tree()
    }

    /// Whether a source is a tree of a checkout, such as wrath's, which changes with every edit
    /// to it, so nothing a style makes from it is recorded.
    fn built_from_a_tree(&self) -> bool {
        self.sources
            .iter()
            .any(|source| source.url.starts_with("tree:"))
    }

    /// Whether this package is built from the seed, before the toolchain.
    pub(crate) fn is_boot(&self) -> bool {
        self.scope == Scope::Boot
    }

    /// Whether fixups apply to it after it's installed.
    pub(crate) fn fixed_up(&self) -> bool {
        self.toolchain != Toolchain::Seed
    }

    /// Where its first source is downloaded from, with `{version}` in it. A source from the
    /// repository has none.
    pub(crate) fn source_url(&self) -> Option<String> {
        let url = &self.sources.first()?.url;
        (!url.starts_with("tree:")).then(|| url.clone())
    }

    /// The target as its project names it: from `arch_names`, or ours when it gives none.
    pub(crate) fn arch_name(&self) -> Result<&str, String> {
        if self.arch_names.is_empty() {
            return Ok(ARCH);
        }
        self.arch_names
            .get(ARCH)
            .map(String::as_str)
            .ok_or_else(|| {
                format!(
                    "`{}` says how its project names targets in `arch_names`, but not `{ARCH}`",
                    self.id
                )
            })
    }

    /// The name its store paths carry after their hash: its name and version, as `jq-1.8.1`.
    pub(crate) fn store_name(&self) -> String {
        let name = self.name();
        match &self.version {
            Some(version) => format!("{name}-{version}"),
            None => name.to_owned(),
        }
    }

    /// Its package's name, without the line: `node` for `node@22`.
    pub(crate) fn name(&self) -> &str {
        self.id.split_once('@').map_or(&self.id, |(name, _)| name)
    }

    /// Refuses a source put somewhere other than inside the source tree: an absolute `into`, or one
    /// with `..` in it.
    fn check_sources(&self) -> Result<(), String> {
        for into in self
            .sources
            .iter()
            .filter_map(|source| source.into.as_deref())
        {
            let inside = Path::new(into)
                .components()
                .all(|part| matches!(part, Component::Normal(_)));
            if !inside {
                return Err(format!(
                    "`{}` puts a source at `{into}`, outside its source tree: name a directory \
                     inside it",
                    self.id
                ));
            }
        }
        Ok(())
    }

    /// Refuses an id or version that can't go in a store path's name.
    fn check_name(&self) -> Result<(), String> {
        let fits = |text: &str| !text.is_empty() && text.bytes().all(store::name_byte);
        if !fits(self.name()) {
            return Err(format!(
                "`{}` can't be an id: use letters, digits and ._+-",
                self.id
            ));
        }
        match &self.version {
            Some(version) if !fits(version) => Err(format!(
                "`{}` has version `{version}`, which can't go in a store path: use letters, \
                 digits and ._+-",
                self.id
            )),
            _ => Ok(()),
        }
    }

    /// The ids of what it depends on.
    pub(crate) fn dep_ids(&self) -> Result<Vec<String>, String> {
        Ok(self.all_deps()?.into_iter().map(|dep| dep.id).collect())
    }

    /// The ids of the dependencies it has that `recipe`, the recipe its style styled, doesn't.
    fn added_deps(&self, recipe: &Package) -> Result<Vec<String>, String> {
        let listed = recipe.dep_ids()?;
        Ok(self
            .dep_ids()?
            .into_iter()
            .filter(|dep| !listed.contains(dep))
            .collect())
    }

    /// All the dependencies, the toolchain's first when the package builds on it, and last what
    /// it needs only at run time, which isn't in its view.
    fn all_deps(&self) -> Result<Vec<Dep>, String> {
        let seed = DepSpec::Full {
            id: "seed".to_owned(),
            view: true,
            rpath: true,
            skip: Some("compilers".to_owned()),
            propagate: Propagate::All,
            exclude: Vec::new(),
        };
        let toolset: Vec<DepSpec> = [DepSpec::Id("wrapper".to_owned()), seed]
            .into_iter()
            .chain(COMPILERS.map(|id| DepSpec::Id(id.to_owned())))
            .collect();
        let base: &[DepSpec] = match self.toolchain {
            Toolchain::Full | Toolchain::Compilers => &toolset,
            Toolchain::Seed => &[],
        };
        let core: Vec<DepSpec> = match self.toolchain {
            Toolchain::Full => CORE_TOOLS
                .iter()
                .map(|id| DepSpec::Id((*id).to_owned()))
                .collect(),
            Toolchain::Compilers | Toolchain::Seed => Vec::new(),
        };
        let runtime = self.runtime_deps.iter().map(|id| Dep {
            id: id.clone(),
            view: false,
            rpath: false,
            skip: Vec::new(),
            propagate: Propagate::None,
            exclude: Vec::new(),
        });
        base.iter()
            .chain(&core)
            .chain(&self.deps)
            .map(DepSpec::resolve)
            .chain(runtime.map(Ok))
            .collect()
    }

    /// The `OPTION_<name>` variables for each option the recipe declares: the value in `set`, or
    /// its default. A list is its items separated by spaces. An option it doesn't declare, or a
    /// value of the wrong type, is refused.
    fn option_exports(
        &self,
        set: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<String, String> {
        let id = &self.id;
        if let Some(name) = set.keys().find(|name| !self.options.contains_key(*name)) {
            if self.options.is_empty() {
                return Err(format!("`{id}` takes no options"));
            }
            let names: Vec<String> = self.options.keys().map(|n| format!("`{n}`")).collect();
            let (last, rest) = names.split_last().expect("the recipe has options");
            let listed = match rest {
                [] => last.clone(),
                _ => format!("{} and {last}", rest.join(", ")),
            };
            return Err(format!("`{id}` has no option `{name}`; it has {listed}"));
        }
        let text_of = |value: &serde_json::Value| match value {
            serde_json::Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let mut exports = String::new();
        for (name, option) in &self.options {
            let value = set.get(name).unwrap_or(&option.default);
            if let Some(kind) = option.kind.refuse(value) {
                return Err(format!("`{id}`'s option `{name}` is {kind}, not {value}"));
            }
            let text = match value {
                serde_json::Value::Array(items) => {
                    items.iter().map(text_of).collect::<Vec<_>>().join(" ")
                }
                other => text_of(other),
            };
            let quoted = text.replace('\'', "'\\''");
            exports.push_str(&format!("export OPTION_{name}='{quoted}'\n"));
        }
        Ok(exports)
    }

    /// The recipe with its options' defaults set at the top of its script, so the script reads
    /// them without defaults of its own.
    fn with_option_defaults(mut self) -> Result<Self, String> {
        // Lower case and underscores, as every other name in a configuration is.
        if let Some(name) = self.options.keys().find(|name| {
            !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        }) {
            return Err(format!(
                "`{}`'s option `{name}` isn't a name: use lower case and `_`, as `enable_tiny`",
                self.id
            ));
        }
        self.script = self.option_exports(&serde_json::Map::new())? + &self.script;
        Ok(self)
    }

    /// This recipe built as `id` with `options`, which its script reads as `OPTION_<name>`
    /// variables set at its top, so the script says what they are and they're part of its key.
    /// `patches` apply after that, in order, from where the script starts.
    pub(crate) fn variant(
        &self,
        id: &str,
        options: &serde_json::Map<String, serde_json::Value>,
        patches: &[String],
    ) -> Result<Self, String> {
        // A styled recipe's build starts from the recipe as it was, with what isn't the recipe's
        // own option given to its style, and is styled again.
        if let (Some(recipe), Some(style)) = (&self.unstyled, &self.style) {
            let (own, given): (serde_json::Map<_, _>, serde_json::Map<_, _>) = options
                .clone()
                .into_iter()
                .partition(|(name, _)| recipe.options.contains_key(name));
            let mut variant = recipe.variant(id, &own, patches)?;
            let table = variant
                .style_options
                .entry(style.clone())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let toml::Value::Table(table) = table {
                for (name, value) in given {
                    let value = serde_json::from_value(value).map_err(|e| e.to_string())?;
                    table.insert(name, value);
                }
            }
            return Ok(variant);
        }
        let defaults = self.option_exports(&serde_json::Map::new())?;
        let script = self.script.strip_prefix(&defaults).unwrap_or(&self.script);
        let mut prelude = self.option_exports(options)?;
        for (index, patch) in patches.iter().enumerate() {
            let end = if patch.ends_with('\n') { "" } else { "\n" };
            prelude.push_str(&format!(
                "patch -p1 <<'WRATH_PATCH_{index}'\n{patch}{end}WRATH_PATCH_{index}\n"
            ));
        }
        let mut deps = self.deps.clone();
        if !patches.is_empty() && !self.dep_ids()?.iter().any(|id| id == "patch") {
            deps.push(DepSpec::Id("patch".to_owned()));
        }
        Ok(Self {
            id: id.to_owned(),
            script: format!("{prelude}{script}"),
            deps,
            ..self.clone()
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipes {
    package: Vec<Package>,
}

const LOADER: &str = "lib/ld-linux-x86-64.so.2";
const SEED_GCC_LIBS: &str = "lib/gcc/x86_64-unknown-linux-gnu/13.2.0";

/// The loader's file name on this target, for programs that name it themselves.
fn loader_name() -> &'static str {
    LOADER.rsplit_once('/').map_or(LOADER, |(_, name)| name)
}

/// A package's action, as a record, under its key.
#[derive(Debug, Clone)]
pub struct PackageRecord {
    /// What its key was worked out from, as [`Description::described`] gives it.
    pub described: serde_json::Value,
    pub key: String,
    pub text: serde_json::Value,
}

/// A built chain: where each package ended up.
#[derive(Debug, Default, Clone)]
pub struct Built {
    pub paths: BTreeMap<String, StorePath>,
    /// The outputs of each package that was split.
    pub outputs: BTreeMap<String, split::Outputs>,
    /// The action record of each package seen.
    pub records: BTreeMap<String, PackageRecord>,
    /// Where each package was built, which is where its record is kept.
    pub temporary: BTreeMap<String, StorePath>,
    pub closures: BTreeMap<String, BTreeSet<StorePath>>,
    /// What each package built here was built with and brings along, for its dependents.
    pub providers: BTreeMap<String, requires::Provider>,
    /// What each package brings into a dependent's view, once worked out.
    pub requirements: BTreeMap<String, requires::Requirements>,
    /// What each package's tools make from what a generation's packages share.
    pub indexes: BTreeMap<String, Vec<Index>>,
    /// The variables each package that declares any reads, for the builds that have it.
    pub search_paths: BTreeMap<String, Vec<SearchPath>>,
}

impl Built {
    /// What of package `id` runs: its programs and libraries, without its headers or docs.
    pub fn run_outputs(&self, id: &str) -> Vec<StorePath> {
        match self.outputs.get(id) {
            Some(outputs) => outputs
                .iter()
                .filter(|(class, _)| matches!(class, split::Class::Out | split::Class::Lib))
                .map(|(_, path)| path.clone())
                .collect(),
            None => vec![self.paths[id].clone()],
        }
    }

    /// What a package's dependents see of it. Documentation isn't part of building against it.
    pub fn output_paths(&self, id: &str) -> Vec<StorePath> {
        match self.outputs.get(id) {
            Some(outputs) => outputs
                .iter()
                .filter(|(class, _)| **class != split::Class::Doc)
                .map(|(_, path)| path.clone())
                .collect(),
            None => vec![self.paths[id].clone()],
        }
    }

    /// The path holding a package's run-time libraries.
    pub fn library_path(&self, id: &str) -> &StorePath {
        self.outputs
            .get(id)
            .and_then(|outputs| outputs.get(&split::Class::Lib))
            .unwrap_or(&self.paths[id])
    }

    /// What a dependency contributes to a key: every output a dependent sees.
    fn reference(&self, id: &str) -> String {
        self.output_paths(id)
            .iter()
            .map(StorePath::hash)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Finds the tree of wrath that `tree:@wrath` sources read: grapes carries the recipe for wrath,
/// built from the tool's own files (0036). Set once by the command, and asked only when wrath is
/// built, since finding it may fetch.
type FindWrath = Box<dyn Fn() -> Result<PathBuf, String> + Send + Sync>;
static WRATH: OnceLock<FindWrath> = OnceLock::new();
static WRATH_FOUND: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// What a `tree:` source starts with to name the wrath checkout instead of grapes.
const WRATH_TREE: &str = "@wrath";

/// Says how to find the tree of wrath this command builds wrath from, for `tree:@wrath` sources.
pub fn set_wrath_tree(find: impl Fn() -> Result<PathBuf, String> + Send + Sync + 'static) {
    let _ = WRATH.set(Box::new(find));
}

/// The tree of wrath this command builds wrath from, found the first time it's needed.
fn wrath_tree() -> Result<PathBuf, String> {
    WRATH_FOUND
        .get_or_init(|| match WRATH.get() {
            Some(find) => find(),
            None => Err("only a checkout of wrath can build wrath from `tree:@wrath`".to_owned()),
        })
        .clone()
}
/// A listed dependency another one brings, and the one that brings it.
pub(crate) type Redundant = (String, String);

/// For each of `packages`, the dependencies it lists by name that another dependency it lists
/// already brings, each with one that brings it: what a recipe can leave out since 0019.
pub(crate) fn redundant_deps(
    lab: &Lab,
    built: &mut Built,
    packages: &[Package],
) -> Result<Vec<(String, Vec<Redundant>)>, String> {
    let mut found = Vec::new();
    for package in packages.iter().filter(|package| !package.is_boot()) {
        let listed: Vec<Dep> = package
            .deps
            .iter()
            .map(DepSpec::resolve)
            .collect::<Result<_, _>>()?;
        let mut redundant = Vec::new();
        for spec in &package.deps {
            // A dependency written as a table says something about itself; it stays.
            let DepSpec::Id(id) = spec else {
                continue;
            };
            let bringers = listed.iter().filter(|other| {
                other.id != *id
                    && other.view
                    && other.propagate != Propagate::None
                    && !other.exclude.contains(id)
            });
            for other in bringers {
                let brought = requires::requirements(lab, built, &other.id)?;
                let public_only = other.propagate == Propagate::Public;
                if brought
                    .get(id)
                    .is_some_and(|private| !(public_only && *private))
                {
                    redundant.push((id.clone(), other.id.clone()));
                    break;
                }
            }
        }
        if !redundant.is_empty() {
            found.push((package.id.clone(), redundant));
        }
    }
    Ok(found)
}

/// `listed` and what each of them brings along (decision 0019). Boot packages keep what they list.
fn with_requirements(
    lab: &Lab,
    package: &Package,
    listed: &[Dep],
    built: &mut Built,
) -> Result<Vec<Dep>, String> {
    let mut deps = listed.to_vec();
    if package.is_boot() {
        return Ok(deps);
    }
    for dep in listed
        .iter()
        .filter(|dep| dep.view && dep.propagate != Propagate::None)
    {
        let brought = requires::requirements(lab, built, &dep.id)?;
        if let Some(excluded) = dep.exclude.iter().find(|id| !brought.contains_key(*id)) {
            return Err(format!(
                "`{}` excludes `{excluded}` from `{}`, which doesn't bring it",
                package.id, dep.id
            ));
        }
        for (id, private) in brought {
            let wanted =
                !(private && dep.propagate == Propagate::Public) && !dep.exclude.contains(&id);
            if wanted && !deps.iter().any(|known| known.id == id) {
                deps.push(Dep {
                    id,
                    view: true,
                    rpath: true,
                    skip: Vec::new(),
                    propagate: Propagate::All,
                    exclude: Vec::new(),
                });
            }
        }
    }
    Ok(deps)
}

pub(crate) fn remove(path: &Path) -> Result<(), String> {
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    run_host(
        Command::new("chmod").args(["-R", "u+w"]).arg(path),
        "making writable",
    )?;
    fs::remove_dir_all(path).map_err(with_path(path))
}

pub(crate) fn fresh(path: &Path) -> Result<(), String> {
    remove(path)?;
    fs::create_dir_all(path).map_err(with_path(path))
}

/// Copies a source file into a build with the store's time. An unpacked archive's files keep the
/// archive's times, so this gives a tool that records when its inputs were made the same answer.
fn copy_settled(from: &Path, to: &Path) -> Result<(), String> {
    whole::draft::copy(from, to).map_err(with_path(from))?;
    let time = filetime::FileTime::from_unix_time(crate::store::STORE_TIME, 0);
    filetime::set_file_mtime(to, time).map_err(with_path(to))
}

/// What sources are fetched over: their hashes pin them, so plain http is as safe as https. Tests
/// fetch from local files too.
#[cfg(not(test))]
const WEB_PROTOCOLS: &str = "https,http";
#[cfg(test)]
const WEB_PROTOCOLS: &str = "https,http,file";

/// [`WEB_PROTOCOLS`] as git's settings. A test's own repository is a file, though a submodule
/// that is still isn't fetched, as git leaves file submodules out by default.
const GIT_PROTOCOLS: &[&str] = &[
    "protocol.allow=never",
    "protocol.https.allow=always",
    "protocol.http.allow=always",
    #[cfg(test)]
    "protocol.file.allow=user",
];

/// Whether `url` is fetched over one of [`WEB_PROTOCOLS`].
fn on_the_web(url: &str) -> bool {
    WEB_PROTOCOLS
        .split(',')
        .any(|protocol| url.starts_with(&format!("{protocol}://")))
}

/// `name`, a path a recipe gives under `dir`, when it stays inside `base`, its repository:
/// relative, without `..`, and not leading out through a link. A recipe never reads the rest of
/// the host.
fn inside(base: &Path, dir: &Path, name: &str) -> Result<PathBuf, String> {
    let named = Path::new(name);
    let outside = || format!("`{name}` isn't inside {}", base.display());
    if named
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(outside());
    }
    let path = dir.join(named);
    let real = path.canonicalize().map_err(with_path(&path))?;
    let base_real = base.canonicalize().map_err(with_path(base))?;
    if real.starts_with(&base_real) {
        Ok(path)
    } else {
        Err(outside())
    }
}

/// The file a recipe names `name` beside it, which stays inside its repository.
fn recipe_file(repository: &Path, origin: &Origin, name: &str) -> Result<PathBuf, String> {
    inside(repository, &repository.join(&origin.dir), name)
}

/// Whether `hash` is a SHA-256 in hex, the only name a kept source goes by. Anything else a
/// recipe or a lock gave as one would be read as a path on the host.
fn is_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Where a build puts what a recipe or style names `name` under `src`: inside `build_dir`, also
/// when the name climbs out of `src` as a style's vendored crates do, and reached through no
/// link an earlier source left.
fn placed(build_dir: &Path, src: &Path, name: &str) -> Result<PathBuf, String> {
    let outside = || format!("`{name}` puts a source outside its build");
    let mut path = src.to_path_buf();
    for part in Path::new(name).components() {
        match part {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                path.pop();
            }
            Component::RootDir | Component::Prefix(_) => return Err(outside()),
        }
    }
    if path == build_dir || !path.starts_with(build_dir) {
        return Err(outside());
    }
    no_links(build_dir, &path)?;
    Ok(path)
}

/// Refuses `path` when anything from `root` down to it is a link. A source unpacked before may
/// have left one, and what's written next would follow it out of the build.
fn no_links(root: &Path, path: &Path) -> Result<(), String> {
    let below = path
        .strip_prefix(root)
        .map_err(|_| format!("{} isn't in {}", path.display(), root.display()))?;
    let mut at = root.to_path_buf();
    for part in below.components() {
        at.push(part);
        match at.symlink_metadata() {
            Ok(found) if found.is_symlink() => {
                return Err(format!(
                    "a source left the link {}, and another would be written through it",
                    at.display()
                ));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

/// Moves what's at `from` to `to`, into the directories `to` has already and over its files,
/// following no link: what an archive unpacked into an empty directory holds, put where an
/// earlier source may have left links.
fn merge(from: &Path, to: &Path) -> Result<(), String> {
    let is_dir = |path: &Path| path.symlink_metadata().is_ok_and(|found| found.is_dir());
    if is_dir(from) && is_dir(to) {
        for entry in fs::read_dir(from).map_err(with_path(from))? {
            let name = entry.map_err(with_path(from))?.file_name();
            merge(&from.join(&name), &to.join(&name))?;
        }
        return Ok(());
    }
    match to.symlink_metadata() {
        Ok(found) if found.is_dir() => fs::remove_dir_all(to).map_err(with_path(to))?,
        Ok(_) => fs::remove_file(to).map_err(with_path(to))?,
        Err(_) => {}
    }
    whole::draft::rename(from, to).map_err(with_path(to))
}

/// `names` in `from`, packed into `to` the same way whenever their files are the same: sorted, with
/// no times, owners or version control, under one top directory as a downloaded source is. `skip`
/// names directories to leave out wherever they are.
fn pack(
    from: &Path,
    names: &[String],
    skip: &[&str],
    to: &Path,
    uid: Option<u32>,
) -> Result<(), String> {
    run_host(
        untrusted::command(&mut Command::new("tar"), uid)
            .args(["--create", "--file"])
            .arg(to)
            .arg("--directory")
            .arg(from)
            .args([
                "--sort=name",
                "--mtime=@0",
                "--owner=0",
                "--group=0",
                "--numeric-owner",
                "--mode=go-w",
                "--format=gnu",
                "--exclude-vcs",
            ])
            .args(skip.iter().map(|name| format!("--exclude={name}")))
            .arg("--transform=flags=r;s,^\\./,,;s,^,tree/,")
            .arg("--")
            .args(names),
        &format!("packing {}", from.display()),
    )
}

/// Where recipes are, in a repository.
const RECIPES: &str = "recipes";

/// What becomes of what the set's locks lack: pins, and records of what styles make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Locks {
    /// Written into them, as in a checkout.
    Written,
    /// An error, as with `--locked` or for a pinned set.
    ReadOnly,
    /// An error for a plan, which pins nothing and so fetches nothing.
    Planned,
}

impl Locks {
    /// Why what a lock lacks is an error, unless it's written.
    fn read_only(self) -> Option<&'static str> {
        match self {
            Self::Written => None,
            Self::ReadOnly => Some(
                "the locks are only read: with `--locked`, or for a pinned grapes, which was \
                 committed without running `wrath dev lint`; `wrath dev lint` in a checkout of \
                 grapes brings its locks up to date",
            ),
            Self::Planned => Some(
                "a plan only reads locks; `wrath dev lint`, or building it, brings a checkout's \
                 up to date",
            ),
        }
    }
}

/// How the set's locks are treated, set once for the command.
static LOCKS: OnceLock<Locks> = OnceLock::new();

/// Makes the set's locks read only, for a set that's pinned rather than a checkout.
pub fn read_only_locks() {
    let _ = LOCKS.set(Locks::ReadOnly);
}

/// Makes the set's locks read only for a plan, unless they're read only already.
pub fn planned_locks() {
    let _ = LOCKS.set(Locks::Planned);
}

fn locks() -> Locks {
    LOCKS.get().copied().unwrap_or(Locks::Written)
}

/// Set when this command only fetches: what no cache has is an error, never built.
static FETCH_ONLY: AtomicBool = AtomicBool::new(false);

/// Makes this command take packages only from caches, building nothing.
pub fn fetch_only() {
    FETCH_ONLY.store(true, Ordering::Relaxed);
}

/// The error for `url` missing from `lock`, which is only read for `why`.
fn unpinned(url: &str, lock: &Lock, why: &str) -> String {
    format!(
        "{url} isn't pinned in {} for `{}`, and {why}",
        lock.file.display(),
        lock.id
    )
}

/// Every recipe file under `recipes/`, as a path from there, such as `gh/ghostty.toml`: the file
/// of one package or of a family, under the first two letters of its name. What's further down is
/// a recipe's own files.
pub(crate) fn recipe_files(repository: &Path) -> Result<Vec<String>, String> {
    let dir = repository.join(RECIPES);
    let tomls = |dir: &Path| -> Result<Vec<String>, String> {
        let names = fs::read_dir(dir)
            .map_err(with_path(dir))?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".toml"));
        Ok(names.collect())
    };
    let mut files = tomls(&dir)?;
    for entry in fs::read_dir(&dir).map_err(with_path(&dir))? {
        let entry = entry.map_err(with_path(&dir))?;
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let shard = entry.file_name().to_string_lossy().into_owned();
            files.extend(
                tomls(&entry.path())?
                    .into_iter()
                    .map(|name| format!("{shard}/{name}")),
            );
        }
    }
    files.sort();
    Ok(files)
}

/// `names` as the borrowed names the builder takes.
pub(crate) fn names_of(names: &[String]) -> Vec<&str> {
    names.iter().map(String::as_str).collect()
}

/// The lock beside each recipe file, as a path from the repository.
fn beside_locks(repository: &Path) -> Result<Vec<PathBuf>, String> {
    if !repository.join(RECIPES).is_dir() {
        return Ok(Vec::new());
    }
    Ok(recipe_files(repository)?
        .iter()
        .map(|file| Origin::of(file, "").lock.file)
        .collect())
}

/// Where a recipe's sources are pinned and what its style made is recorded: the lock beside its
/// file, under its id. `file` is a path from the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lock {
    pub(crate) file: PathBuf,
    pub(crate) id: String,
}

/// Where a recipe was read from: the directory its own `files` are in, relative to the
/// repository, and its lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(crate) dir: PathBuf,
    pub(crate) lock: Lock,
}

impl Default for Origin {
    fn default() -> Self {
        Self::of("recipe.toml", "recipe")
    }
}

impl Origin {
    /// Where the recipe `id` in `file`, a path from `recipes/`, comes from: one in
    /// `gh/ghostty.toml` has its own files in `gh/ghostty/` and its lock in `gh/ghostty.lock`.
    pub(crate) fn of(file: &str, id: &str) -> Self {
        let stem = file.strip_suffix(".toml").unwrap_or(file);
        let dir = Path::new(RECIPES).join(stem);
        Self {
            lock: Lock {
                file: PathBuf::from(format!("{}.lock", dir.display())),
                id: id.to_owned(),
            },
            dir,
        }
    }
}

/// What a lock beside a recipe file holds for one of its packages: what its style made, when it
/// has one, and its pins.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageLock {
    style: Option<String>,
    record: Option<String>,
    from: Option<String>,
    #[serde(default)]
    deps: Vec<String>,
    #[serde(default)]
    sources: Vec<Pinned>,
}

impl PackageLock {
    fn made(&self) -> Option<Made> {
        Some(Made {
            style: self.style.clone()?,
            record: self.record.clone()?,
            from: self.from.clone()?,
            deps: self.deps.clone(),
        })
    }
}

/// What a recipe's style made, as its lock records it, so a plan needn't read its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Made {
    /// The style that made it.
    style: String,
    /// The digest of what it made: the script, and the sources and dependencies it added.
    record: String,
    /// The digest of what it was made from: the style's code, and the recipe's options, sources
    /// and own files.
    from: String,
    /// The dependencies it added.
    deps: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pinned {
    url: String,
    hash: String,
}

/// The lock at `file`, by package id. A lock that isn't there yet pins nothing.
fn read_lock(file: &Path) -> Result<BTreeMap<String, PackageLock>, String> {
    static READ: Memo<PathBuf, BTreeMap<String, PackageLock>> = Memo::new();
    let path = file.to_owned();
    READ.get(&path, std::slice::from_ref(&path), || read_lock_now(file))
        .map(|locks| (*locks).clone())
}

fn read_lock_now(file: &Path) -> Result<BTreeMap<String, PackageLock>, String> {
    match fs::read_to_string(file) {
        Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(with_path(file)(e)),
    }
}

/// Writes a lock whole, so nothing reading it at the same time sees part of it.
fn write_lock(file: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(with_path(dir))?;
    }
    whole::write(file, text).map_err(with_path(file))
}

/// `locks` as a lock's text: a table per package, its sources in the order of their URLs.
fn lock_text(locks: &BTreeMap<String, PackageLock>) -> String {
    let quoted = |text: &str| toml::Value::String(text.to_owned()).to_string();
    let key = |id: &str| {
        let bare = id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if bare { id.to_owned() } else { quoted(id) }
    };
    let mut text = String::new();
    // A package with nothing pinned or recorded has no table.
    for (id, lock) in locks
        .iter()
        .filter(|(_, lock)| lock.made().is_some() || !lock.sources.is_empty())
    {
        if !text.is_empty() {
            text.push('\n');
        }
        let key = key(id);
        text.push_str(&format!("[{key}]\n"));
        if let Some(Made {
            style,
            record,
            from,
            deps,
        }) = lock.made()
        {
            let deps: Vec<String> = deps.iter().map(|dep| quoted(dep)).collect();
            text.push_str(&format!(
                "style = {}\nrecord = {}\nfrom = {}\ndeps = [{}]\n",
                quoted(&style),
                quoted(&record),
                quoted(&from),
                deps.join(", ")
            ));
        }
        let mut sources = lock.sources.clone();
        sources.sort_by(|a, b| a.url.cmp(&b.url));
        for Pinned { url, hash } in &sources {
            text.push_str(&format!(
                "\n[[{key}.sources]]\nurl = {}\nhash = {}\n",
                quoted(url),
                quoted(hash)
            ));
        }
    }
    text
}

/// Every pin, by URL, and what each lock pins: each lock, package id and URL.
type Pins = (
    BTreeMap<String, String>,
    BTreeSet<(PathBuf, String, String)>,
);

/// The pinned hashes of sources, in the lock beside each recipe file. A URL not pinned yet is
/// pinned in its recipe's lock the first time it's fetched.
#[derive(Clone)]
pub(crate) struct Sources {
    repository: PathBuf,
    /// Every pin, by URL.
    pins: BTreeMap<String, String>,
    /// What each lock pins: each lock, package id and URL.
    pinned: BTreeSet<(PathBuf, String, String)>,
    /// What becomes of what the locks lack.
    locks: Locks,
}

impl Sources {
    pub(crate) fn load(repository: &Path) -> Result<Self, String> {
        static LOADED: Memo<PathBuf, Pins> = Memo::new();
        let beside = beside_locks(repository)?;
        let files: Vec<PathBuf> = beside.iter().map(|lock| repository.join(lock)).collect();
        let loaded = LOADED.get(&repository.to_owned(), &files, || {
            Self::read_pins(repository, &beside)
        })?;
        let (pins, pinned) = Pins::clone(&loaded);
        Ok(Self {
            repository: repository.to_owned(),
            pins,
            pinned,
            locks: locks(),
        })
    }

    /// Every pin in `locks`, by URL, and what each lock pins.
    fn read_pins(repository: &Path, locks: &[PathBuf]) -> Result<Pins, String> {
        let mut pins: BTreeMap<String, String> = BTreeMap::new();
        let mut pinned_by: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut pinned = BTreeSet::new();
        for lock in locks {
            for (id, package) in read_lock(&repository.join(lock))? {
                for Pinned { url, hash } in package.sources {
                    if let Some(other) = pins.get(&url)
                        && *other != hash
                    {
                        return Err(format!(
                            "{url} is pinned as {hash} in {} and as {other} in {}",
                            lock.display(),
                            pinned_by[&url].display()
                        ));
                    }
                    pinned_by.insert(url.clone(), lock.clone());
                    pinned.insert((lock.clone(), id.clone(), url.clone()));
                    pins.insert(url, hash);
                }
            }
        }
        Ok((pins, pinned))
    }

    /// Records in `lock` what a style made, in place of what it recorded before.
    fn remember(&self, lock: &Lock, made: &Made) -> Result<(), String> {
        let file = self.repository.join(&lock.file);
        let mut locks = read_lock(&file)?;
        let entry = locks.entry(lock.id.clone()).or_default();
        entry.style = Some(made.style.clone());
        entry.record = Some(made.record.clone());
        entry.from = Some(made.from.clone());
        entry.deps.clone_from(&made.deps);
        write_lock(&file, &lock_text(&locks))
    }

    /// Pins `url` as `hash` in `lock`.
    fn pin(&mut self, url: &str, hash: &str, lock: &Lock) -> Result<(), String> {
        self.pins.insert(url.to_owned(), hash.to_owned());
        self.pinned
            .insert((lock.file.clone(), lock.id.clone(), url.to_owned()));
        let file = self.repository.join(&lock.file);
        let mut locks = read_lock(&file)?;
        let sources = &mut locks.entry(lock.id.clone()).or_default().sources;
        sources.retain(|pinned| pinned.url != url);
        sources.push(Pinned {
            url: url.to_owned(),
            hash: hash.to_owned(),
        });
        write_lock(&file, &lock_text(&locks))
    }

    /// The hash of `source`, from the recipe or a lock when either knows it, so working out
    /// keys fetches only what was never pinned.
    fn hash_of(&mut self, lab: &Lab, source: &Source, lock: &Lock) -> Result<String, String> {
        let known = if source.url.starts_with("tree:") {
            None
        } else {
            source
                .sha256
                .clone()
                .or_else(|| self.pins.get(&source.url).cloned())
        };
        match known {
            // Pinned by another recipe's lock, it's pinned in this one's too, as fetching does.
            Some(hash) if source.sha256.is_none() && !self.holds(lock, &source.url) => {
                if let Some(why) = self.locks.read_only() {
                    return Err(unpinned(&source.url, lock, why));
                }
                self.pin(&source.url, &hash, lock)?;
                Ok(hash)
            }
            Some(hash) => Ok(hash),
            None => self.fetch_source(lab, source, lock).map(|(_, hash)| hash),
        }
    }

    /// Where `source` is on the host, with its hash, pinned in `lock` unless the recipe carries
    /// its hash. A source another lock pins is pinned in `lock` too, so each lock pins all its
    /// recipes fetch, and removing a recipe removes only its own pins.
    pub(crate) fn fetch_source(
        &mut self,
        lab: &Lab,
        source: &Source,
        lock: &Lock,
    ) -> Result<(PathBuf, String), String> {
        if let Some(tree) = source.url.strip_prefix("tree:") {
            return self.fetch_tree(lab, tree, &source.include);
        }
        let unpinned_here = source.sha256.is_none() && !self.holds(lock, &source.url);
        if unpinned_here && let Some(why) = self.locks.read_only() {
            return Err(unpinned(&source.url, lock, why));
        }
        let (path, hash) = if source.url.starts_with("git+") {
            self.fetch_git(lab, &source.url)?
        } else {
            self.fetch(lab, source)?
        };
        if unpinned_here {
            self.pin(&source.url, &hash, lock)?;
        }
        Ok((path, hash))
    }

    /// Whether `lock` pins `url`.
    fn holds(&self, lock: &Lock, url: &str) -> bool {
        self.pinned
            .contains(&(lock.file.clone(), lock.id.clone(), url.to_owned()))
    }

    /// The files `include` names in `tree`, a directory relative to the repository, or under the
    /// wrath checkout for `@wrath/...`, packed by [`pack`]. Named by its hash, which isn't pinned:
    /// the tree is the repository's own and changes with it.
    fn fetch_tree(
        &mut self,
        lab: &Lab,
        tree: &str,
        include: &[String],
    ) -> Result<(PathBuf, String), String> {
        let (base, tree) = match tree.strip_prefix(WRATH_TREE) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                (wrath_tree()?, rest.trim_start_matches('/'))
            }
            Some(_) | None => (self.repository.clone(), tree),
        };
        let from = inside(&base, &base, tree)?;
        let mut include = include.to_vec();
        include.sort();
        if let Some(missing) = include.iter().find(|name| !from.join(name).exists()) {
            return Err(format!("{} has no `{missing}`", from.display()));
        }
        for name in &include {
            inside(&base, &from, name)?;
        }
        let dir = lab.work.join("sources");
        // What was built in the repository, `target`, is left out.
        let skip = ["target"];
        let pack_now = || -> Result<String, String> {
            fs::create_dir_all(&dir).map_err(with_path(&dir))?;
            let partial = dir.join(format!("tree.partial{}", std::process::id()));
            pack(&from, &include, &skip, &partial, None)?;
            let hash = sha256_of(&partial)?;
            let path = dir.join(&hash);
            whole::file(&partial, &path).map_err(with_path(&path))?;
            Ok(hash)
        };
        // Packed once for as long as no file in it changes, and while what was packed is kept.
        static PACKED: Memo<(PathBuf, PathBuf, Vec<String>), String> = Memo::new();
        let named: Vec<PathBuf> = include.iter().map(|name| from.join(name)).collect();
        let files = memo::files_under(&named, &skip);
        let key = (dir.clone(), from.clone(), include.clone());
        let mut hash = String::clone(&*PACKED.get(&key, &files, pack_now)?);
        if !dir.join(&hash).is_file() {
            hash = pack_now()?;
        }
        Ok((dir.join(&hash), hash))
    }

    /// Where the commit `url` names, `git+REPOSITORY#COMMIT`, is on the host, with its hash: the
    /// commit cloned with its submodules from any host and packed by [`pack`], so the hash is of
    /// the files, not of how a host compresses an archive (decision 0028). It's pinned in
    /// a lock the first time.
    fn fetch_git(&mut self, lab: &Lab, url: &str) -> Result<(PathBuf, String), String> {
        let dir = lab.work.join("sources");
        fs::create_dir_all(&dir).map_err(with_path(&dir))?;
        let known = self.pins.get(url).cloned();
        if let Some(hash) = known.as_deref().filter(|hash| !is_sha256(hash)) {
            return Err(format!("{url}: `{hash}` isn't a SHA-256"));
        }
        if let Some(hash) = &known
            && dir.join(hash).is_file()
        {
            return Ok((dir.join(hash), hash.clone()));
        }
        let (repository, commit) = url
            .strip_prefix("git+")
            .and_then(|rest| rest.split_once('#'))
            .ok_or_else(|| format!("{url} names no commit after `#`"))?;
        if !on_the_web(repository) {
            return Err(format!("{url}: a repository is fetched over https or http"));
        }
        let is_hash = matches!(commit.len(), 40 | 64)
            && commit
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !is_hash {
            return Err(format!(
                "{url} names no commit after `#`, only its full hash is one"
            ));
        }
        crate::progress::clear();
        eprintln!(
            "  fetch  {repository} at {}",
            &commit[..commit.len().min(12)]
        );
        let work = dir.join(format!("git.{}", std::process::id()));
        let checkout = work.join("checkout");
        let partial = work.join("tree.tar");
        fresh(&work)?;
        fs::create_dir(&checkout).map_err(with_path(&checkout))?;
        let uid = untrusted::uid(&work);
        untrusted::give(&work, uid)?;
        untrusted::give(&checkout, uid)?;
        let git = |args: &[&str]| {
            run_host(
                untrusted::command(&mut Command::new("git"), uid)
                    .arg("-C")
                    .arg(&checkout)
                    .args(["-c", "advice.detachedHead=false"])
                    // Submodules too come over the web, never from files, SSH or a command.
                    .args(GIT_PROTOCOLS.iter().flat_map(|setting| ["-c", setting]))
                    .args(args)
                    // The host's own settings, such as `insteadOf` or filters, change nothing.
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("HOME", &work),
                &format!("fetching {commit} of {repository}"),
            )
        };
        git(&["init", "--quiet"])?;
        // Most hosts hand out one commit by its hash; for those that don't, everything.
        let fetch = || {
            git(&["fetch", "--quiet", "--depth", "1", "--", repository, commit])
                .or_else(|_| git(&["fetch", "--quiet", "--tags", "--", repository]))
                .and_then(|()| git(&["checkout", "--quiet", commit]))
                .and_then(|()| {
                    git(&[
                        "submodule",
                        "update",
                        "--quiet",
                        "--init",
                        "--recursive",
                        "--depth",
                        "1",
                    ])
                })
                .map_err(|e| format!("{url}: {e}"))
                .and_then(|()| pack(&checkout, &[".".to_owned()], &[], &partial, uid))
        };
        crate::progress::fetching_source(last_part(repository), None, fetch)
            .and_then(|()| untrusted::take(&partial, uid))
            .inspect_err(|_| drop(remove(&work)))?;
        let hash = sha256_of(&partial)?;
        if let Some(known) = &known
            && hash != *known
        {
            remove(&work)?;
            return Err(format!("{url} has hash {hash}, and {known} is pinned"));
        }
        let path = dir.join(&hash);
        whole::file(&partial, &path).map_err(with_path(&path))?;
        remove(&work)?;
        Ok((path, hash))
    }

    /// Where `source` is on the host, with its hash. Downloads are kept by their hash, so a
    /// source pinned in a lock or by its recipe that's kept already isn't fetched again, and two
    /// URLs ending alike never share a file.
    fn fetch(&mut self, lab: &Lab, source: &Source) -> Result<(PathBuf, String), String> {
        let url = source.url.as_str();
        let expected = source.sha256.as_deref();
        let dir = lab.work.join("sources");
        fs::create_dir_all(&dir).map_err(with_path(&dir))?;
        let known = expected.or_else(|| self.pins.get(url).map(String::as_str));
        if let Some(hash) = known.filter(|hash| !is_sha256(hash)) {
            return Err(format!("{url}: `{hash}` isn't a SHA-256"));
        }
        if let Some(hash) = known
            && dir.join(hash).is_file()
        {
            return Ok((dir.join(hash), hash.to_owned()));
        }
        if !on_the_web(url) {
            return Err(format!("{url}: a source is fetched over https or http"));
        }
        // The whole URL: its last part alone, such as a Go module's `v1.2.9.zip`, says little.
        crate::progress::clear();
        eprintln!(
            "  fetch  {}",
            url.split_once("://").map_or(url, |(_, rest)| rest)
        );
        let work = dir.join(format!("fetch.{}", std::process::id()));
        fresh(&work)?;
        let uid = untrusted::uid(&work);
        untrusted::give(&work, uid)?;
        let partial = work.join("download");
        let mut curl = Command::new("curl");
        curl.args(["-q", "--fail", "--location", "--silent", "--show-error"])
            // Never a local file, SSH or another protocol, even where a redirect points.
            .args(["--proto", &format!("={WEB_PROTOCOLS}")])
            .args(["--proto-redir", &format!("={WEB_PROTOCOLS}")])
            // Five tries over about half a minute outlast a network still coming up.
            .args(["--max-time", "1800", "--retry", "5", "--output"])
            .arg(&partial)
            .arg(url)
            .env("HOME", &work);
        let download = || {
            run_host(
                untrusted::command(&mut curl, uid),
                &format!("downloading {url}"),
            )
        };
        crate::progress::fetching_source(last_part(url), Some(&partial), download)
            .map_err(gone)
            .and_then(|()| untrusted::take(&partial, uid))
            .inspect_err(|_| drop(remove(&work)))?;
        if is_web_page(&partial)? {
            remove(&work)?;
            return Err(format!(
                "{url} gave a web page, such as a sign-in or missing-release page"
            ));
        }
        if known.is_none()
            && let Some(sri) = &source.integrity
            && let Err(e) = crate::integrity::check(&partial, url, sri)
        {
            remove(&work)?;
            return Err(e);
        }
        let hash = sha256_of(&partial)?;
        if let Some(known) = known
            && hash != known
        {
            remove(&work)?;
            let what = if expected.is_some() {
                "was expected"
            } else {
                "is pinned"
            };
            return Err(format!("{url} has hash {hash}, and {known} {what}"));
        }
        let path = dir.join(&hash);
        whole::file(&partial, &path).map_err(with_path(&path))?;
        remove(&work)?;
        Ok((path, hash))
    }
}

/// The last part of `url`, which is enough to say what's still being fetched.
fn last_part(url: &str) -> &str {
    url.trim_end_matches('/').rsplit('/').next().unwrap_or(url)
}

/// A failed download's error, saying what to do when the file is gone from where the recipe
/// says, as a vendor's old releases are once a newer one is out.
fn gone(error: String) -> String {
    let missing = ["returned error: 404", "returned error: 410"];
    if !missing.iter().any(|code| error.contains(code)) {
        return error;
    }
    format!(
        "{error}\n  the file is gone from there, as a maker's old releases are once a newer one \
         is out; a newer grapes may have a recipe for what they offer now (`wrath update grapes`), \
         and `wrath dev outdated` shows which recipes' downloads are gone"
    )
}

/// Whether the file at `path` starts as an HTML page does, which a forge hands out with a
/// success status for a release it doesn't have or one that needs signing in.
fn is_web_page(path: &Path) -> Result<bool, String> {
    let mut start = [0; 512];
    let read = fs::File::open(path)
        .and_then(|mut file| file.read(&mut start))
        .map_err(with_path(path))?;
    let text = String::from_utf8_lossy(&start[..read]);
    let text = text.trim_start().to_ascii_lowercase();
    Ok(text.starts_with("<!doctype html") || text.starts_with("<html"))
}

pub(crate) fn load(repository: &Path, recipes: &str) -> Result<Vec<Package>, String> {
    static PARSED: Memo<PathBuf, Recipes> = Memo::new();
    let path = repository.join(RECIPES).join(recipes);
    let parsed = PARSED.get(&path, std::slice::from_ref(&path), || {
        let text = fs::read_to_string(&path).map_err(with_path(&path))?;
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    })?;
    let mut parsed = Recipes::clone(&parsed);
    key_lines(&mut parsed.package).map_err(|e| format!("{}: {e}", path.display()))?;
    let styles = styles(repository)?;
    let locked = read_lock(&repository.join(Origin::of(recipes, "").lock.file))?;
    parsed
        .package
        .into_iter()
        .map(|mut package| {
            package.origin = Origin::of(recipes, &package.id);
            package.made = locked.get(&package.id).and_then(PackageLock::made);
            package
                .check_name()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            package
                .check_style(&styles)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            package
                .check_sources()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let arch_name = package
                .arch_name()
                .map_err(|e| format!("{}: {e}", path.display()))?
                .to_owned();
            for source in &mut package.sources {
                source.url = expand(&source.url, package.version.as_deref(), &arch_name);
            }
            package.script = with_version(&package.script, package.version.as_deref());
            for smoke in &mut package.smoke {
                *smoke = with_version(smoke, package.version.as_deref());
            }
            package
                .with_option_defaults()
                .map_err(|e| format!("{}: {e}", path.display()))
        })
        .collect()
}

/// Gives each line of a package in one file its own id: the default, the newest unless one says
/// `default = true`, keeps the package's id, and every other line has the series it tracks after
/// an `@`, so `track = "22."` is `node@22` (0065).
fn key_lines(packages: &mut [Package]) -> Result<(), String> {
    if let Some(package) = packages.iter().find(|package| package.id.contains('@')) {
        return Err(format!(
            "`{}` can't be an id: a line of a package is the package's id with `track`",
            package.id
        ));
    }
    let ids: BTreeSet<String> = packages.iter().map(|package| package.id.clone()).collect();
    for id in ids {
        let mut lines: Vec<&mut Package> = packages
            .iter_mut()
            .filter(|package| package.id == id)
            .collect();
        if lines.len() < 2 {
            continue;
        }
        let version = |package: &Package| package.version.clone().unwrap_or_default();
        let default = match lines.iter().filter(|line| line.default).count() {
            0 => lines
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| crate::upstream::compare(&version(a), &version(b)))
                .map_or(0, |(at, _)| at),
            1 => lines.iter().position(|line| line.default).unwrap_or(0),
            _ => {
                return Err(format!(
                    "`{id}` has more than one default; one line says `default = true`"
                ));
            }
        };
        let mut tracked = BTreeSet::new();
        for (at, line) in lines.iter_mut().enumerate() {
            if at == default {
                continue;
            }
            let Some(series) = line
                .track
                .as_deref()
                .map(|track| track.trim_end_matches('.'))
            else {
                let version = version(line);
                let series = version.split('.').next().unwrap_or_default();
                return Err(format!(
                    "`{id}` {version} is one of its lines, so it says which with `track`, \
                     such as `track = \"{series}.\"`"
                ));
            };
            if !tracked.insert(series.to_owned()) {
                return Err(format!("`{id}` has two lines tracking `{series}.`"));
            }
            line.id = format!("{id}@{series}");
        }
    }
    Ok(())
}

/// What a failed build said it was missing, from the end of its log.
#[derive(Debug, PartialEq, Eq)]
enum Missing {
    Program(String),
    /// A pkg-config module.
    Module(String),
    Header(String),
    /// An autoconf macro left unexpanded in `configure`, which the shell then runs as a command.
    Macro(String),
    /// A place outside the package's prefix that its install wrote to, which is read-only.
    Outside(String),
}

/// What the last lines of `log` say a build was missing, when they say it the way Meson,
/// configure, a compiler or the shell do.
fn missing_in(log: &str) -> Option<Missing> {
    let between = |line: &str, start: &str, end: &str| {
        let rest = &line[line.find(start)? + start.len()..];
        Some(rest[..rest.find(end)?].to_owned())
    };
    log.lines().rev().take(40).find_map(|line| {
        if let Some(name) = between(line, "ERROR: Program '", "' not found") {
            return Some(Missing::Program(name));
        }
        if let Some(name) = between(line, "Dependency \"", "\" not found") {
            return Some(Missing::Module(name));
        }
        if let Some(name) =
            line.strip_prefix("Looking for a fallback subproject for the dependency ")
        {
            return Some(Missing::Module(name.trim().to_owned()));
        }
        if line.contains("no suitable Python interpreter") {
            return Some(Missing::Program("python3".to_owned()));
        }
        if let Some(name) = between(line, "fatal error: ", ": No such file or directory") {
            return Some(Missing::Header(name));
        }
        if let Some(place) = line
            .strip_prefix("Installing ")
            .and_then(|l| l.rsplit(" to ").next())
            && place.starts_with('/')
            && !place.starts_with("/wrath/store/")
        {
            return Some(Missing::Outside(place.to_owned()));
        }
        if line.contains("Read-only file system")
            && let Some(place) = between(line, "'/", "'")
        {
            return Some(Missing::Outside(format!("/{place}")));
        }
        let program = line
            .strip_suffix(": command not found")?
            .rsplit(": ")
            .next()?;
        let macro_like = program.contains('_')
            && program
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        Some(match macro_like {
            true => Missing::Macro(program.to_owned()),
            false => Missing::Program(program.to_owned()),
        })
    })
}

/// Which built recipe has what a build was missing, said as what to do about it.
fn failure_hint(lab: &Lab, built: &Built, missing: &Missing) -> String {
    let (what, name, file, places): (&str, &str, String, &[&str]) = match missing {
        Missing::Macro(name) => {
            return format!(
                "`{name}` is an autoconf macro configure was made without: when it's made in \
                 the build, aclocal finds the macros of every dependency once automake is one"
            );
        }
        Missing::Outside(place) => {
            return format!(
                "it installs into `{place}`, outside its prefix: set the option for that \
                 directory to one under the prefix"
            );
        }
        Missing::Program(name) => ("the program", name, name.clone(), &["bin"]),
        Missing::Module(name) => (
            "the pkg-config module",
            name,
            format!("{name}.pc"),
            &["lib/pkgconfig", "share/pkgconfig"],
        ),
        Missing::Header(name) => ("the header", name, name.clone(), &["include"]),
    };
    let has = built.paths.keys().find(|id| {
        built.output_paths(id).iter().any(|path| {
            places
                .iter()
                .any(|place| lab.on_host(path).join(place).join(&file).exists())
        })
    });
    match (has, missing) {
        (None, _) => format!("no recipe built so far has {what} `{name}`; one may need writing"),
        (Some(id), Missing::Header(_)) => format!(
            "`{id}` has {what} `{name}`: add it to `deps`, or to `propagates` of the \
             library whose headers include it"
        ),
        (Some(id), _) => format!("`{id}` has {what} `{name}`: add it to `deps`"),
    }
}

/// Where build styles are, beside the recipes.
const STYLES: &str = "styles";

/// The build styles in `repository`, loaded again only when one of them changes.
fn styles(repository: &Path) -> Result<Arc<Vec<Style>>, String> {
    static LOADED: Memo<PathBuf, Vec<Style>> = Memo::new();
    let dir = repository.join(STYLES);
    let mut files: Vec<PathBuf> = match fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|e| e == "star"))
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    let mut stamped = files.clone();
    stamped.push(dir);
    LOADED.get(&repository.to_owned(), &stamped, || {
        files
            .iter()
            .map(|file| {
                let text = fs::read_to_string(file).map_err(with_path(file))?;
                style::load(&file.display().to_string(), &text)
            })
            .collect()
    })
}

/// The recipes in `recipes`, with the script of each that has a build style made by it. A styled
/// recipe's first source is fetched, if it hasn't been, for the style to read.
pub(crate) fn load_styled(
    lab: &Lab,
    repository: &Path,
    recipes: &str,
) -> Result<Vec<Package>, String> {
    let mut packages = load(repository, recipes)?;
    if !packages.iter().any(|package| package.styled) {
        return Ok(packages);
    }
    let styles = styles(repository)?;
    let mut sources = Sources::load(repository)?;
    for package in packages.iter_mut().filter(|package| package.styled) {
        *package = style_one(lab, repository, &styles, &mut sources, package.clone())?;
    }
    Ok(packages)
}

/// The recipes in `files` that `wanted` needs, each styled as it's reached. Recipes nothing
/// wanted needs aren't styled, so their sources aren't fetched: a configuration costs what it
/// uses, however many recipes there are.
pub(crate) fn load_reached(
    lab: &Lab,
    repository: &Path,
    files: &[&str],
    wanted: &[&str],
) -> Result<Vec<Package>, String> {
    let mut packages = Vec::new();
    for file in files {
        packages.extend(load(repository, file)?);
    }
    if !packages.iter().any(|package| package.styled) {
        return reached(packages, wanted, Ok);
    }
    let styles = styles(repository)?;
    let mut sources = Sources::load(repository)?;
    reached(packages, wanted, |package| {
        style_one(lab, repository, &styles, &mut sources, package)
    })
}

/// The packages `wanted` needs, and what those need in turn, with `style` run on each styled one
/// before its dependencies are followed, since a style adds some. Ids no package has are left
/// for whoever builds to report.
fn reached(
    packages: Vec<Package>,
    wanted: &[&str],
    mut style: impl FnMut(Package) -> Result<Package, String>,
) -> Result<Vec<Package>, String> {
    let mut waiting: BTreeMap<String, Package> = packages
        .into_iter()
        .map(|package| (package.id.clone(), package))
        .collect();
    let mut queue: Vec<String> = wanted.iter().rev().map(|id| (*id).to_owned()).collect();
    let mut found = Vec::new();
    while let Some(id) = queue.pop() {
        let Some(package) = waiting.remove(&id) else {
            continue;
        };
        let package = if package.styled {
            style(package)?
        } else {
            package
        };
        queue.extend(package.dep_ids()?.into_iter().rev());
        found.push(package);
    }
    Ok(found)
}

/// `package` styled: planned from what its lock records, when that was made from what it would be
/// made from now, or else with its style's script. What a style makes for a checkout of the set
/// is recorded in the lock; a pinned set's lock has to have it already. A recipe built from a tree
/// of a checkout is always styled, and never recorded.
fn style_one(
    lab: &Lab,
    repository: &Path,
    styles: &[Style],
    sources: &mut Sources,
    package: Package,
) -> Result<Package, String> {
    if package.built_from_a_tree() {
        return style_now(lab, repository, styles, sources, package);
    }
    if let Some(made) = package.made.clone()
        && let Some(style) = styles.iter().find(|style| style.name() == made.style)
        && made_from(lab, repository, sources, &package, style)? == made.from
    {
        return package.planned_from(made);
    }
    let lock = package.origin.lock.clone();
    let recorded = package.made.clone();
    let styled = style_now(lab, repository, styles, sources, package)?;
    let (Some(style), Some(record)) = (&styled.style, &styled.record) else {
        return Ok(styled);
    };
    // A build made from the recipe under another name isn't what the lock records.
    if lock.id != styled.id {
        return Ok(styled);
    }
    let unstyled = styled
        .unstyled
        .as_deref()
        .expect("a styled package keeps its recipe");
    let style = styles
        .iter()
        .find(|found| found.name() == style)
        .expect("its style loaded");
    let made = Made {
        style: style.name().to_owned(),
        record: record.clone(),
        from: made_from(lab, repository, sources, unstyled, style)?,
        deps: styled.added_deps(unstyled)?,
    };
    if recorded.as_ref() != Some(&made) {
        if let Some(why) = sources.locks.read_only() {
            return Err(format!(
                "`{}`'s lock doesn't record what its style makes now, and {why}",
                styled.id
            ));
        }
        // Said, since it changes the checkout.
        eprintln!("  record {}, in its lock", styled.id);
        sources.remember(&lock, &made)?;
    }
    Ok(styled)
}

/// The digest of what `package`'s style makes its script from: the style's code, and the
/// recipe's name, version, style tables, dependencies, sources and own files. Every one changes
/// what the style makes or what's recorded of it, such as the dependencies it adds that the
/// recipe doesn't list.
fn made_from(
    lab: &Lab,
    repository: &Path,
    sources: &mut Sources,
    package: &Package,
    style: &Style,
) -> Result<String, String> {
    // All of them, so naming another style is seen though the recorded one has no table.
    let options = serde_json::to_value(&package.style_options)
        .map_err(|e| e.to_string())?
        .to_string();
    let mut parts = vec![
        "from".to_owned(),
        style.name().to_owned(),
        style.digest().to_owned(),
        package.id.clone(),
        package.version.clone().unwrap_or_default(),
        options,
        package.dep_ids()?.join(" "),
    ];
    for source in &package.sources {
        parts.push(sources.hash_of(lab, source, &package.origin.lock)?);
    }
    for name in &package.files {
        let file = recipe_file(repository, &package.origin, name)?;
        parts.push(sha256_of(&file)?);
    }
    Ok(digest(&parts))
}

/// The SHA-256 of `parts`, each preceded by its length so no two lists of parts run together.
fn digest(parts: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    crate::store::hex(&hasher.finalize())
}

/// `package` with its style's script, its first source fetched, if it hasn't been, for the style to
/// read, and the digest of what the style made.
fn style_now(
    lab: &Lab,
    repository: &Path,
    styles: &[Style],
    sources: &mut Sources,
    package: Package,
) -> Result<Package, String> {
    let first = package
        .sources
        .first()
        .ok_or_else(|| format!("`{}` has a build style but no source", package.id))?;
    let (archive, _) = sources.fetch_source(lab, first, &package.origin.lock)?;
    let top = || top_files(&archive);
    // A file among the recipe's own, such as a lock kept for a project that ships none, is read
    // from there; anything else from the source.
    let read = |path: &str| {
        if package.files.iter().any(|name| name == path) {
            let file = repository.join(&package.origin.dir).join(path);
            fs::read_to_string(&file).map_err(with_path(&file))
        } else {
            read_in(&archive, path)
        }
    };
    let mut styled = package.clone().styled_by(styles, &top, &read)?;
    // What the style made: the script, the dependencies and the sources it added, each source by
    // its hash, so a record differs whenever what's built from it would.
    let mut parts = vec![styled.script.clone()];
    parts.extend(styled.added_deps(&package)?);
    for source in &styled.sources[package.sources.len()..] {
        let hash = match &source.sha256 {
            Some(hash) => hash.clone(),
            None => sources.hash_of(lab, source, &package.origin.lock)?,
        };
        parts.push(format!(
            "{} {:?} {} {hash}",
            source.url, source.into, source.file
        ));
    }
    styled.record = Some(digest(&parts));
    styled.unstyled = Some(Box::new(package));
    Ok(styled)
}

/// A build of a styled recipe, styled again with the options it sets.
pub(crate) fn restyled(lab: &Lab, repository: &Path, package: Package) -> Result<Package, String> {
    if !package.styled {
        return Ok(package);
    }
    let styles = styles(repository)?;
    let mut sources = Sources::load(repository)?;
    style_one(lab, repository, &styles, &mut sources, package)
}

impl Package {
    /// Refuses fields that are neither the recipe's nor its style's options, and a style beside
    /// a script. A recipe with no script, or one that names a style, is built by a style.
    fn check_style(&mut self, styles: &[Style]) -> Result<(), String> {
        for name in self.style_options.keys() {
            if !styles.iter().any(|style| style.name() == name) {
                return Err(format!(
                    "`{}` has `{name}`, which is neither a recipe field nor a build style",
                    self.id
                ));
            }
        }
        if self.style_options.len() > 1 {
            return Err(format!(
                "`{}` gives options to more than one style",
                self.id
            ));
        }
        let names_style = !self.style_options.is_empty();
        if names_style && !self.script.is_empty() {
            return Err(format!(
                "`{}` has a script and a build style; a style makes the script",
                self.id
            ));
        }
        self.styled = names_style || self.script.is_empty();
        Ok(())
    }

    /// The recipe planned from what its lock records its style made: the dependencies the style
    /// added and the digest of what it made, but not the script, which a build styles it for.
    fn planned_from(self, made: Made) -> Result<Self, String> {
        let mut planned = self.clone();
        let listed = self.dep_ids()?;
        planned.deps.extend(
            made.deps
                .into_iter()
                .filter(|dep| !listed.contains(dep))
                .map(DepSpec::Id),
        );
        planned.style = Some(made.style);
        planned.record = Some(made.record);
        planned.planned = true;
        planned.unstyled = Some(Box::new(self));
        Ok(planned)
    }

    /// The recipe with its style's script, after its options, and the style's dependencies and
    /// sources added. `top` lists the files at the top of its first source, and `read` reads one.
    fn styled_by(
        mut self,
        styles: &[Style],
        top: &dyn Fn() -> Result<Vec<String>, String>,
        read: &dyn Fn(&str) -> Result<String, String>,
    ) -> Result<Self, String> {
        let style = match self.style_options.keys().next() {
            Some(name) => styles
                .iter()
                .find(|style| style.name() == name)
                .ok_or_else(|| {
                    let names: Vec<&str> = styles.iter().map(Style::name).collect();
                    format!(
                        "`{}` builds with the {name} style, and the styles are {}",
                        self.id,
                        names.join(", ")
                    )
                })?,
            None => found_style(&self.id, styles, &top()?)?,
        };
        let mut set = BTreeMap::new();
        if let Some(toml::Value::Table(table)) = self.style_options.get(style.name()) {
            for (name, value) in table {
                let json = serde_json::to_value(value).map_err(|e| e.to_string())?;
                let value = style::from_json(json).map_err(|e| e.to_string())?;
                set.insert(name.clone(), value);
            }
        }
        let version = self.version.clone().unwrap_or_default();
        let target = wrath_starlark::style::Target { arch: ARCH, os: OS };
        let record = style.run(&self.id, &version, target, &set, read)?;
        self.script
            .push_str(&with_version(&record.script, self.version.as_deref()));
        let listed = self.dep_ids()?;
        for dep in record.deps {
            if !listed.contains(&dep) {
                self.deps.push(DepSpec::Id(dep));
            }
        }
        self.sources
            .extend(record.sources.into_iter().map(|source| Source {
                url: source.url,
                into: source.into,
                include: Vec::new(),
                sha256: source.sha256,
                integrity: source.integrity,
                file: source.file,
            }));
        self.style = Some(style.name().to_owned());
        Ok(self)
    }
}

/// The style the files at the top of a source pick: the one whose lock is there, or with no lock,
/// the one whose build file is there.
fn found_style<'a>(id: &str, styles: &'a [Style], top: &[String]) -> Result<&'a Style, String> {
    let has = |names: &[String]| names.iter().any(|name| top.contains(name));
    for (kind, picks) in [
        ("lock", Style::locks as fn(&Style) -> &[String]),
        ("build file", Style::files),
    ] {
        let found: Vec<&Style> = styles.iter().filter(|style| has(picks(style))).collect();
        match found[..] {
            [] => {}
            [style] => return Ok(style),
            _ => {
                let names: Vec<&str> = found.iter().map(|style| style.name()).collect();
                return Err(format!(
                    "`{id}`'s source has a {kind} for each of {}: name one with its table, \
                     such as `[package.{}]`",
                    names.join(" and "),
                    names[0]
                ));
            }
        }
    }
    Err(format!(
        "`{id}` has no script, and nothing at the top of its source picks a build style: give it \
         a style's table, such as `[package.meson]`, or a `script`"
    ))
}

/// The names at the top of the source archive at `archive`, under its top directory, kept beside
/// it like what [`read_in`] reads.
fn top_files(archive: &Path) -> Result<Vec<String>, String> {
    let mut name = archive.as_os_str().to_owned();
    name.push(".files");
    let kept = PathBuf::from(name).join("%%top");
    if let Ok(text) = fs::read_to_string(&kept) {
        return Ok(text.lines().map(str::to_owned).collect());
    }
    let listing = listing(archive)?;
    let top = top_directory(&listing);
    let mut names = BTreeSet::new();
    for line in listing.lines() {
        let inside = match top {
            Some(top) => line
                .strip_prefix(top)
                .and_then(|rest| rest.strip_prefix('/')),
            None => Some(line),
        };
        if let Some(name) = inside.and_then(|rest| rest.split('/').next())
            && !name.is_empty()
        {
            names.insert(name.to_owned());
        }
    }
    let text: String = names.iter().map(|name| format!("{name}\n")).collect();
    if let Some(dir) = kept.parent() {
        fs::create_dir_all(dir).map_err(with_path(dir))?;
    }
    whole::write(&kept, &text).map_err(with_path(&kept))?;
    Ok(names.into_iter().collect())
}

/// `url` with `{version}`, `{series}` and `{underscored}`, the version with underscores for dots
/// as some projects tag releases (`NSS_3_133_RTM`), when the recipe has a version, and the
/// target's names, `arch_name` being how its project names the target, filled in.
fn expand(url: &str, version: Option<&str>, arch_name: &str) -> String {
    let url = match version {
        Some(version) => url
            .replace("{version}", version)
            .replace("{series}", &series(version))
            .replace("{underscored}", &version.replace('.', "_")),
        None => url.to_owned(),
    };
    url.replace("{arch_name}", arch_name)
        .replace("{arch}", ARCH)
        .replace("{os}", OS)
        .replace("{target}", &format!("{ARCH}-{OS}"))
        .replace("{triple}", TRIPLE)
}

/// `script` with each `{version}` the recipe's version, as in its sources; a shell's `${version}`
/// is left alone.
fn with_version(script: &str, version: Option<&str>) -> String {
    let Some(version) = version else {
        return script.to_owned();
    };
    let mut out = String::with_capacity(script.len());
    let mut rest = script;
    while let Some(at) = rest.find("{version}") {
        out.push_str(&rest[..at]);
        out.push_str(if rest[..at].ends_with('$') {
            "{version}"
        } else {
            version
        });
        rest = &rest[at + "{version}".len()..];
    }
    out.push_str(rest);
    out
}

/// The release series a version belongs to, as GNOME names its download directories: `2.84` for
/// `2.84.4`, and the major version alone from 40 on, so `51` for `51.1`.
fn series(version: &str) -> String {
    let mut parts = version.split('.');
    let major = parts.next().unwrap_or_default();
    match (major.parse::<u64>(), parts.next()) {
        (Ok(number), Some(minor)) if number < 40 => format!("{major}.{minor}"),
        _ => major.to_owned(),
    }
}

/// A recipe from its TOML, for tests elsewhere in the crate.
#[cfg(test)]
pub(crate) fn recipe_from_str(text: &str) -> Package {
    toml::from_str::<Recipes>(text)
        .expect("the test recipe parses")
        .package
        .remove(0)
        .with_option_defaults()
        .expect("the test recipe's options are right")
}

#[cfg(test)]
mod series_tests {
    #[test]
    fn a_series_is_major_and_minor_or_from_40_the_major_alone() {
        assert_eq!(super::series("2.84.4"), "2.84");
        assert_eq!(super::series("1.10.8"), "1.10");
        assert_eq!(super::series("51.1"), "51");
        assert_eq!(super::series("7"), "7");
    }

    #[test]
    fn a_script_has_the_version_where_it_says_so_but_not_in_a_shell_variable() {
        let script = "make VERSION={version}\necho ${version} v{version}\n";
        assert_eq!(
            super::with_version(script, Some("2.1")),
            "make VERSION=2.1\necho ${version} v2.1\n"
        );
        assert_eq!(super::with_version(script, None), script);
    }

    #[test]
    fn a_smoke_has_the_version_where_it_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(super::RECIPES).join("ap/app.toml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "[[package]]\nid = \"app\"\nversion = \"2.1\"\nscope = \"runtime\"\nscript = \"\"\n\
             smoke = [\"bin/app --version | grep -q {version}\"]\n",
        )
        .unwrap();
        let app = super::load(dir.path(), "ap/app.toml").unwrap().remove(0);
        assert_eq!(app.smoke, ["bin/app --version | grep -q 2.1"]);
    }

    /// The packages in a recipe file of `node` at `lines`, each a version, its `track` and whether
    /// it says it's the default, or the error loading them.
    fn lines_of(lines: &[(&str, Option<&str>, bool)]) -> Result<Vec<(String, String)>, String> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(super::RECIPES).join("no/node.toml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut text = String::new();
        for (version, track, default) in lines {
            text.push_str(&format!(
                "[[package]]\nid = \"node\"\nversion = \"{version}\"\nscope = \"runtime\"\n\
                 script = \"\"\n"
            ));
            if let Some(track) = track {
                text.push_str(&format!("track = \"{track}\"\n"));
            }
            if *default {
                text.push_str("default = true\n");
            }
        }
        std::fs::write(&file, text).unwrap();
        Ok(super::load(dir.path(), "no/node.toml")?
            .into_iter()
            .map(|package| (package.id.clone(), package.store_name()))
            .collect())
    }

    #[test]
    fn a_recipe_file_keeps_lines_of_a_package_by_the_series_each_tracks() {
        let lines = [
            ("24.11.1", Some("24."), false),
            ("26.2.0", None, false),
            ("22.21.0", Some("22."), false),
        ];
        assert_eq!(
            lines_of(&lines).unwrap(),
            [
                ("node@24".to_owned(), "node-24.11.1".to_owned()),
                ("node".to_owned(), "node-26.2.0".to_owned()),
                ("node@22".to_owned(), "node-22.21.0".to_owned()),
            ]
        );
        // An older line can be the default, and then the newest one is a line too.
        let lines = [("24.11.1", None, true), ("26.2.0", Some("26."), false)];
        assert_eq!(
            lines_of(&lines).unwrap(),
            [
                ("node".to_owned(), "node-24.11.1".to_owned()),
                ("node@26".to_owned(), "node-26.2.0".to_owned()),
            ]
        );
    }

    #[test]
    fn each_line_but_the_default_says_its_series() {
        let error = lines_of(&[("24.11.1", None, false), ("26.2.0", None, false)]).unwrap_err();
        assert!(
            error.ends_with(
                "`node` 24.11.1 is one of its lines, so it says which with `track`, \
                 such as `track = \"24.\"`"
            ),
            "{error}"
        );
        let error =
            lines_of(&[("24.11.1", Some("24."), true), ("26.2.0", None, true)]).unwrap_err();
        assert!(
            error.ends_with("`node` has more than one default; one line says `default = true`"),
            "{error}"
        );
        let error = lines_of(&[
            ("24.11.1", Some("24."), false),
            ("24.12.0", Some("24."), false),
            ("26.2.0", None, false),
        ])
        .unwrap_err();
        assert!(
            error.ends_with("`node` has two lines tracking `24.`"),
            "{error}"
        );
    }

    #[test]
    fn a_url_names_the_version_its_series_or_the_version_with_underscores() {
        let url = "https://example.org/{series}/NSS_{underscored}_RTM/nss-{version}.tar.gz";
        assert_eq!(
            super::expand(url, Some("3.133"), "x86_64"),
            "https://example.org/3.133/NSS_3_133_RTM/nss-3.133.tar.gz"
        );
    }

    #[test]
    fn a_recipe_says_how_its_project_names_the_target() {
        let go = super::recipe_from_str(
            "[[package]]\nid = \"go\"\nscope = \"runtime\"\nscript = \"\"\n\
             arch_names = { x86_64 = \"amd64\", aarch64 = \"arm64\" }\n",
        );
        assert_eq!(go.arch_name().unwrap(), "amd64");
        assert_eq!(
            super::expand(
                "go-{version}.linux-{arch_name}.tar.gz",
                Some("1.27"),
                "amd64"
            ),
            "go-1.27.linux-amd64.tar.gz"
        );
        let plain = super::recipe_from_str(
            "[[package]]\nid = \"jq\"\nscope = \"runtime\"\nscript = \"\"\n",
        );
        assert_eq!(plain.arch_name().unwrap(), super::ARCH);
        let other = super::recipe_from_str(
            "[[package]]\nid = \"x\"\nscope = \"runtime\"\nscript = \"\"\n\
             arch_names = { aarch64 = \"arm64\" }\n",
        );
        assert!(other.arch_name().unwrap_err().contains("but not `x86_64`"));
        assert_eq!(super::loader_name(), "ld-linux-x86-64.so.2");
    }

    #[test]
    fn a_url_names_the_target_as_projects_spell_it() {
        let url = "https://example.org/{os}/{arch}/x-{version}-{triple}.tar.xz?for={target}";
        assert_eq!(
            super::expand(url, Some("1.0"), "x86_64"),
            "https://example.org/linux/x86_64/x-1.0-x86_64-unknown-linux-gnu.tar.xz?for=x86_64-linux"
        );
    }
}

/// Fetches `package`'s sources, those a style added included.
fn fetch_all(
    sources: &mut Sources,
    lab: &Lab,
    package: &Package,
) -> Result<Vec<(Source, PathBuf, String)>, String> {
    let mut fetched = Vec::new();
    for source in &package.sources {
        let (path, hash) = sources.fetch_source(lab, source, &package.origin.lock)?;
        fetched.push((source.clone(), path, hash));
    }
    Ok(fetched)
}

/// The text of `relative`, a path inside the source archive at `archive`, under its top directory.
/// Archives are kept by their hash, so what was read from one, or found missing from it, is kept
/// beside it and known from there next time, which spares a plan unpacking every lock.
fn read_in(archive: &Path, relative: &str) -> Result<String, String> {
    let mut name = archive.as_os_str().to_owned();
    name.push(".files");
    let dir = PathBuf::from(name);
    let flat = relative.replace('/', "%");
    let kept = dir.join(&flat);
    let missing = dir.join(format!("{flat}%%missing"));
    let lacks = || format!("the source has no `{relative}`");
    if let Ok(text) = fs::read_to_string(&kept) {
        return Ok(text);
    }
    if missing.exists() {
        return Err(lacks());
    }
    let found = unpack_one(archive, relative)?;
    let (path, text) = match &found {
        Some(text) => (&kept, text.as_str()),
        None => (&missing, ""),
    };
    fs::create_dir_all(&dir)
        .and_then(|()| whole::write(path, text))
        .map_err(with_path(path))?;
    found.ok_or_else(lacks)
}

/// The names in an archive, a tarball or a zip, one per line.
fn listing(archive: &Path) -> Result<String, String> {
    let uid = untrusted::uid(archive);
    if is_zip(archive) {
        return untrusted::as_uid(uid.map(|uid| (uid, uid)), || {
            let zip = opened_zip(archive)?;
            let names: Vec<_> = zip.file_names().filter_map(Result::ok).collect();
            Ok(names.join("\n"))
        });
    }
    let listed = crate::process::output(
        untrusted::command(Command::new("tar").arg("-tf").arg(archive), uid),
        &format!("listing {}", archive.display()),
    )?;
    Ok(String::from_utf8_lossy(&listed).into_owned())
}

/// The directory everything in an archive is under, as a release's `project-1.0/`, when there
/// is one. Some archives, such as font releases, hold their files with nothing around them.
fn top_directory(listing: &str) -> Option<&str> {
    let top = listing.lines().next()?.split('/').next()?;
    let mut has_files = false;
    for line in listing.lines() {
        // Some archives list the directory itself without its slash, as `openssh-10.0p1`.
        match line.strip_prefix(top) {
            Some("" | "/") => {}
            Some(rest) if rest.starts_with('/') => has_files = true,
            _ => return None,
        }
    }
    has_files.then_some(top)
}

/// Whether `archive` is a zip, by its first bytes, as some releases come only as one.
fn is_zip(archive: &Path) -> bool {
    let mut magic = [0; 4];
    fs::File::open(archive)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok_and(|()| &magic == b"PK\x03\x04")
}

fn opened_zip(archive: &Path) -> Result<zip::ZipArchive<fs::File>, String> {
    let file = fs::File::open(archive).map_err(with_path(archive))?;
    zip::ZipArchive::new(file).map_err(|e| format!("{}: {e}", archive.display()))
}

/// Unpacks a source archive into `target`, without the directory around its files. It's unpacked
/// into an empty directory beside `target` first and moved in from there, so nothing in it is
/// written through a link an earlier source left in `target`.
fn unpack(archive: &Path, target: &Path) -> Result<(), String> {
    fs::create_dir_all(target).map_err(with_path(target))?;
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let beside = target.with_file_name(format!(".{name}.unpacking"));
    // Fails when anything is there already, a link too.
    fs::create_dir(&beside).map_err(with_path(&beside))?;
    unpack_alone(archive, &beside)?;
    merge(&beside, target)?;
    fs::remove_dir_all(&beside).map_err(with_path(&beside))
}

/// Unpacks a source archive into `target`, an empty directory.
fn unpack_alone(archive: &Path, target: &Path) -> Result<(), String> {
    let names = listing(archive)?;
    store::usual_umask();
    let uid = untrusted::uid(target);
    untrusted::give(target, uid)?;
    if is_zip(archive) {
        return untrusted::as_uid(uid.map(|uid| (uid, uid)), || {
            let mut zip = opened_zip(archive)?;
            let unpacked = if top_directory(&names).is_some() {
                zip.extract_unwrapped_root_dir(target, |_: &Path| true)
            } else {
                zip.extract(target)
            };
            unpacked.map_err(|e| format!("unpacking {}: {e}", archive.display()))
        });
    }
    let mut command = Command::new("tar");
    untrusted::command(&mut command, uid);
    // Owners and modes from the archive stay out, also when building as root.
    command.args(["--no-same-owner", "--no-same-permissions", "-xf"]);
    command.arg(archive).arg("-C").arg(target);
    if top_directory(&names).is_some() {
        command.arg("--strip-components=1");
    }
    run_host(&mut command, &format!("unpacking {}", archive.display()))
}

/// The text of `relative` in `archive`, or `None` when the archive doesn't have it.
fn unpack_one(archive: &Path, relative: &str) -> Result<Option<String>, String> {
    let names = listing(archive)?;
    if names.is_empty() {
        return Err(format!("{} is empty", archive.display()));
    }
    let path = match top_directory(&names) {
        Some(top) => format!("{top}/{relative}"),
        None => relative.to_owned(),
    };
    let uid = untrusted::uid(archive);
    if is_zip(archive) {
        return untrusted::as_uid(uid.map(|uid| (uid, uid)), || {
            let mut zip = opened_zip(archive)?;
            let mut file = match zip.by_name(&path) {
                Ok(file) => file,
                Err(zip::result::ZipError::FileNotFound) => return Ok(None),
                Err(e) => return Err(format!("{}: {e}", archive.display())),
            };
            let mut text = String::new();
            file.read_to_string(&mut text)
                .map_err(|_| format!("`{relative}` isn't text"))?;
            Ok(Some(text))
        });
    }
    // An archive appended to can hold a file twice, and unpacking it leaves the last one.
    let copies = names.lines().filter(|name| *name == path).count();
    if copies == 0 {
        return Ok(None);
    }
    let unpacked = crate::process::output(
        untrusted::command(&mut Command::new("tar"), uid)
            .arg("-xOf")
            .arg(archive)
            .arg(format!("--occurrence={copies}"))
            .arg(path),
        &format!("unpacking `{relative}`"),
    )?;
    String::from_utf8(unpacked)
        .map(Some)
        .map_err(|_| format!("`{relative}` isn't text"))
}

/// What stands for the arm in a package's key: boot packages had one of their own.
fn arm_key(package: &Package) -> &'static str {
    if package.is_boot() { BOOT_ARM } else { ARM }
}

pub(crate) fn built_from_seed(seed: &StorePath) -> Built {
    let mut built = Built::default();
    built.paths.insert("seed".to_owned(), seed.clone());
    built.closures.insert("seed".to_owned(), BTreeSet::new());
    built
}

/// Whether `package` is moved to a path named by its contents once it's built.
pub(crate) fn content_addressed(package: &Package) -> bool {
    !package.is_boot()
}

/// Whether what dependents' keys read of every output of `id`, its directories, libraries and
/// `.pc` files, can be read: from the store, a listing kept beside it, or a cache's trace.
fn readable(lab: &Lab, built: &Built, id: &str) -> bool {
    match built.outputs.get(id) {
        Some(outputs) => outputs.values().all(|path| crate::cache::known(lab, path)),
        None => crate::cache::known(lab, &built.paths[id]),
    }
}

pub(crate) fn remember_outputs(built: &mut Built, package: &Package, record: &str) {
    let outputs: split::Outputs = record
        .split(' ')
        .filter_map(|part| part.split_once('='))
        .filter_map(|(name, hash)| Some((split::class_named(name)?, StorePath::from_hash(hash))))
        .collect();
    built
        .paths
        .insert(package.id.clone(), outputs[&split::Class::Out].clone());
    built.outputs.insert(package.id.clone(), outputs);
}

/// What everything else builds on, and a program built with it to show it works. The toolchain
/// is these and what they need, wherever their recipes are.
pub(crate) const TOOLCHAIN: [&str; 6] = [
    "wrapper",
    "linux-headers",
    "binutils",
    "glibc",
    "gcc",
    "hello",
];

/// Builds the toolchain, reusing what's already built.
pub fn build_toolchain(lab: &Lab, repository: &Path) -> Result<Built, String> {
    build_toolchain_onto(lab, repository, built_from_seed(&seed::path(lab)?))
}

/// Builds what of the toolchain `built` doesn't have already, onto it.
pub(crate) fn build_toolchain_onto(
    lab: &Lab,
    repository: &Path,
    mut built: Built,
) -> Result<Built, String> {
    let seed = seed::path(lab)?;
    let mut sources = Sources::load(repository)?;
    let files = recipe_files(repository)?;
    let reached = load_reached(lab, repository, &names_of(&files), &TOOLCHAIN)?
        .into_iter()
        .filter(|package| !built.paths.contains_key(&package.id))
        .collect();
    let packages = in_order(reached, |id| built.paths.contains_key(id))?;
    for package in &packages {
        if let Some(prepared) =
            build_one(lab, repository, package, &seed, &mut sources, &mut built)?
        {
            crate::fixup::run(lab, package, &prepared, &mut built, false)?;
            remove(&prepared.build_dir)?;
        }
    }
    Ok(built)
}

/// What a build ran with, for the steps that come after it.
#[derive(Debug)]
pub(crate) struct Prepared {
    pub(crate) out: StorePath,
    pub(crate) closure: BTreeSet<StorePath>,
    pub(crate) view: View,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) limits: Limits,
    pub(crate) build_dir: PathBuf,
    pub(crate) dep_paths: Vec<StorePath>,
    /// Held until the package is where it ends up, so another build of the same key waits for it.
    pub(crate) _lock: fs::File,
}

/// The machines packages are built for, which every key has, so another one's never match.
const TARGET: &str = "x86_64-linux-gnu";

/// The target as recipes name it (0032): in sources as `{arch}`, `{os}`, `{target}` and
/// `{triple}`, and in scripts as `$WRATH_ARCH`, `$WRATH_OS` and `$WRATH_TRIPLE`. One target for
/// now; these become the toolset's once there are more.
const ARCH: &str = "x86_64";
const OS: &str = "linux";
const TRIPLE: &str = "x86_64-unknown-linux-gnu";
/// What goes into a package's key from its recipe, before any dependency. `source_hashes` are
/// its sources', in order. A styled package's are its recipe's, as written, and the digest of what
/// its style made, so a plan knows its key from its lock without reading its source.
///
/// Every field is named here, so a new one doesn't compile until it's either in the key or said
/// not to change what's built: a key that leaves a field out reuses a build that's wrong for it.
fn recipe_parts(
    repository: &Path,
    package: &Package,
    source_hashes: &[&str],
) -> Result<Vec<Vec<u8>>, String> {
    if let (Some(recipe), Some(record)) = (&package.unstyled, &package.record) {
        let own = source_hashes
            .get(..recipe.sources.len())
            .ok_or_else(|| format!("`{}` has fewer source hashes than sources", package.id))?;
        let mut parts = recipe_parts(repository, recipe, own)?;
        parts.push(format!("record {record}").into_bytes());
        return Ok(parts);
    }
    let Package {
        id,
        version,
        scope,
        arch_names,
        whole,
        propagates,
        propagate_private,
        sources,
        files,
        script,
        wrap,
        // In the key as the dependencies they add, which `package_key` names.
        toolchain: _,
        deps: _,
        runtime_deps: _,
        runs,
        // Their values reach the build only through `script`, which they're written into.
        options: _,
        style_options: _,
        styled: _,
        style: _,
        // A styled package's key is its recipe's and the digest of what its style made, above.
        unstyled: _,
        made: _,
        record: _,
        planned: _,
        // Where its files are, which are in the key by what they hold.
        origin,
        // What a generation makes from the packages, not this package's build.
        indexes: _,
        // What its dependents' builds see, in their keys as what it expands to there.
        search_paths: _,
        // What people read about it, and whether a cache may hand it on.
        description: _,
        homepage: _,
        redistribute: _,
        // For update checks, which line is the default, the tests and how long a build may be
        // quiet: none changes what's built.
        track: _,
        default: _,
        hold: _,
        silent_for: _,
        smoke: _,
        check_build: _,
        check: _,
        check_in_view: _,
        check_deps: _,
    } = package;
    let mut parts: Vec<Vec<u8>> = vec![
        TARGET.as_bytes().to_vec(),
        arm_key(package).as_bytes().to_vec(),
        // Whether it builds under /usr or its own prefix.
        format!("{scope:?}").into_bytes(),
        id.as_bytes().to_vec(),
        version.as_deref().unwrap_or_default().as_bytes().to_vec(),
        script.as_bytes().to_vec(),
        vec![u8::from(*wrap), u8::from(*whole)],
    ];
    // Scripts read the name it gives this target, which no source's hash covers.
    if !arch_names.is_empty() {
        parts.push(format!("arch_names {arch_names:?}").into_bytes());
    }
    if !propagates.is_empty() || !propagate_private {
        parts.push(format!("propagates {propagates:?} {propagate_private}").into_bytes());
    }
    if !runs.is_empty() {
        parts.push(format!("runs {runs:?} {RUNS_WRAPPER} {RUNS_WRAPPING}").into_bytes());
    }
    for name in files {
        let path = recipe_file(repository, origin, name)?;
        parts.push(fs::read(&path).map_err(with_path(&path))?);
    }
    parts.extend(source_hashes.iter().map(|hash| hash.as_bytes().to_vec()));
    parts.extend(sources.iter().map(source_part));
    Ok(parts)
}

/// What each program of a package with `runs` is replaced by: it puts the package's own directory
/// of what it runs, `libexec/wrath-runs`, first on `PATH` and runs the program, moved to
/// `wrapped/` so it finds `../share` and `../lib` as it did from `bin`, with the arguments and
/// `argv[0]` it was given. Built with the package, as `NAME` names each program.
const RUNS_WRAPPER: &str = r#"#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    (void)argc;
    char prefix[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", prefix, sizeof prefix - 1);
    if (n < 0) {
        perror("/proc/self/exe");
        return 127;
    }
    prefix[n] = 0;
    for (int up = 0; up < 2; up++) {
        char *slash = strrchr(prefix, '/');
        if (slash) *slash = 0;
    }
    static char runs[PATH_MAX], real[PATH_MAX];
    snprintf(runs, sizeof runs, "%s/libexec/wrath-runs", prefix);
    snprintf(real, sizeof real, "%s/wrapped/%s", prefix, NAME);
    const char *path = getenv("PATH");
    size_t size = strlen(runs) + (path ? strlen(path) : 0) + 2;
    char *joined = malloc(size);
    if (!joined) return 127;
    if (path && *path) snprintf(joined, size, "%s:%s", runs, path);
    else snprintf(joined, size, "%s", runs);
    setenv("PATH", joined, 1);
    execv(real, argv);
    perror(real);
    return 127;
}
"#;

/// The end of a build script for a package with `runs`: links to each program it runs from its
/// `runtime_deps`, and its programs wrapped to find those first. Empty without `runs`.
fn runs_script(lab: &Lab, package: &Package, built: &Built) -> Result<String, String> {
    if package.runs.is_empty() {
        return Ok(String::new());
    }
    let id = &package.id;
    let bin_of = |dep: &str| lab.on_host(&built.paths[dep]).join("bin");
    let mut links = BTreeMap::new();
    for wanted in &package.runs {
        let found: Vec<(&str, String)> = match wanted.split_once('/') {
            Some((dep, program)) => {
                if !package.runtime_deps.iter().any(|d| d == dep) {
                    return Err(format!(
                        "`{id}` runs `{wanted}`, and `{dep}` isn't one of its runtime_deps"
                    ));
                }
                let bin = bin_of(dep);
                if program == "*" {
                    fs::read_dir(&bin)
                        .map_err(with_path(&bin))?
                        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                        .map(|name| (dep, name))
                        .collect()
                } else if bin.join(program).exists() {
                    vec![(dep, program.to_owned())]
                } else {
                    Vec::new()
                }
            }
            None => package
                .runtime_deps
                .iter()
                .filter(|dep| bin_of(dep).join(wanted).exists())
                .map(|dep| (dep.as_str(), wanted.clone()))
                .collect(),
        };
        match found.as_slice() {
            [] => {
                return Err(format!(
                    "`{id}` runs `{wanted}`, which none of its runtime_deps has in `bin`"
                ));
            }
            [_, _, ..] if !wanted.contains('/') => {
                let deps: Vec<&str> = found.iter().map(|(dep, _)| *dep).collect();
                return Err(format!(
                    "`{id}` runs `{wanted}`, which {} each have; name one, as `{}/{wanted}`",
                    deps.join(" and "),
                    deps[0]
                ));
            }
            _ => {}
        }
        for (dep, name) in found {
            let target = format!("{}/bin/{name}", built.paths[dep].inside());
            links.insert(name, target);
        }
    }
    let mut script = String::from(
        "\n# What `runs` names, first on the PATH of each of its programs.\n\
         runs=$DEST$PREFIX/libexec/wrath-runs\n\
         mkdir -p $runs $DEST$PREFIX/wrapped\n",
    );
    for (name, target) in &links {
        script.push_str(&format!("ln -s {target} $runs/{name}\n"));
    }
    script.push_str(&format!(
        "cat > /build/wrath-runs.c <<'C'\n{RUNS_WRAPPER}C\n{RUNS_WRAPPING}"
    ));
    Ok(script)
}

/// How a package with `runs` has each of its programs wrapped, after the wrapper's source is
/// written. Static, so a wrapper refers to nothing, as the compiler would have it refer to every
/// library its build had.
const RUNS_WRAPPING: &str = r#"for program in $DEST$PREFIX/bin/*; do
  [ -f "$program" ] && [ ! -L "$program" ] || continue
  name=${program##*/}
  mv "$program" $DEST$PREFIX/wrapped/
  cc -static -O2 -DNAME="\"$name\"" -o "$program" /build/wrath-runs.c
done
"#;

/// Where a source goes in the tree. What it holds is in the key as its hash.
fn source_part(source: &Source) -> Vec<u8> {
    let Source {
        into,
        file,
        // The hash covers what these fetch and take.
        url: _,
        include: _,
        sha256: _,
        integrity: _,
    } = source;
    format!("source {into:?} {file}").into_bytes()
}

/// A package's key of `kind`: its recipe, and its dependencies as named by `reference`.
fn package_key(
    kind: &str,
    recipe: &[Vec<u8>],
    deps: &[Dep],
    reference: impl Fn(&Dep) -> String,
) -> StorePath {
    let dep_texts: Vec<String> = deps
        .iter()
        .map(|dep| {
            // Every field is named, so a new one doesn't compile until it's keyed.
            let Dep {
                id,
                view,
                rpath,
                skip,
                propagate,
                exclude,
            } = dep;
            let mut text = format!("{id} {} {view} {rpath} {skip:?}", reference(dep));
            // Only a choice that differs from the default changes a key.
            if *propagate != Propagate::All || !exclude.is_empty() {
                text.push_str(&format!(" {propagate:?} {exclude:?}"));
            }
            text
        })
        .collect();
    let parts: Vec<&[u8]> = recipe
        .iter()
        .map(Vec::as_slice)
        .chain(dep_texts.iter().map(String::as_bytes))
        .collect();
    StorePath::derive(kind, &parts)
}

/// Builds one package. `None` means it was built before.
pub(crate) fn build_one(
    lab: &Lab,
    repository: &Path,
    package: &Package,
    seed: &StorePath,
    sources: &mut Sources,
    built: &mut Built,
) -> Result<Option<Prepared>, String> {
    build_package(lab, repository, package, seed, sources, built, false)
}

/// Builds `package` again even when it's built, at its temporary path, to run what only its build
/// tree has, such as its tests. What was built before stays as it was, record and all, and so does
/// `built`, so what's built after it still gets its outputs. The caller removes the build when
/// done with it. A package that isn't moved to its content address is never built again, since
/// its temporary path is where it lives.
pub(crate) fn rebuild_one(
    lab: &Lab,
    repository: &Path,
    package: &Package,
    seed: &StorePath,
    sources: &mut Sources,
    built: &Built,
) -> Result<Option<Prepared>, String> {
    if !content_addressed(package) {
        return Ok(None);
    }
    let mut again = built.clone();
    build_package(lab, repository, package, seed, sources, &mut again, true)
}

/// What a build of `id` builds with, given the dependencies `deps`: the seed, and each one's
/// paths and what they run with, all of which must be in the store before it runs.
pub(crate) fn build_closure<'a>(
    built: &Built,
    seed: &StorePath,
    id: &str,
    deps: impl Iterator<Item = &'a str>,
) -> Result<BTreeSet<StorePath>, String> {
    let mut closure = BTreeSet::from([seed.clone()]);
    for dep in deps {
        let path = built
            .paths
            .get(dep)
            .ok_or_else(|| format!("`{id}` needs `{dep}`, not built before it"))?;
        closure.insert(path.clone());
        closure.extend(built.output_paths(dep));
        closure.extend(built.closures[dep].iter().cloned());
    }
    Ok(closure)
}

/// Works out how to build `package`: its key, sources and view, recorded in `built`. Says when
/// it's built already, by this process or another.
pub(crate) fn begin(
    lab: &Lab,
    repository: &Path,
    package: &Package,
    seed: &StorePath,
    sources: &mut Sources,
    built: &mut Built,
    again: bool,
) -> Result<Begun, String> {
    let listed = package.all_deps()?;
    let deps = with_requirements(lab, package, &listed, built)?;
    let closure = build_closure(
        built,
        seed,
        &package.id,
        deps.iter().map(|dep| dep.id.as_str()),
    )?;

    // Pinned sources are known by their hashes, and a planned package by its lock, so nothing is
    // fetched or styled for a package that's built already.
    let hashes = package
        .sources
        .iter()
        .map(|source| sources.hash_of(lab, source, &package.origin.lock))
        .collect::<Result<Vec<String>, String>>()?;
    let source_hashes: Vec<&str> = hashes.iter().map(String::as_str).collect();
    let recipe = recipe_parts(repository, package, &source_hashes)?;
    let declared = |id: &str| built.search_paths.get(id).cloned().unwrap_or_default();
    let in_view: Vec<(&str, Vec<StorePath>)> = deps
        .iter()
        .filter(|dep| dep.view)
        .map(|dep| (dep.id.as_str(), built.output_paths(&dep.id)))
        .collect();
    let failed = std::cell::RefCell::new(None);
    let searched = search_path_values(&in_view, declared, |output, file| {
        crate::cache::has_dir(lab, output, file).unwrap_or_else(|e| {
            failed.borrow_mut().get_or_insert(e);
            false
        })
    });
    if let Some(e) = failed.into_inner() {
        return Err(e);
    }
    let inside = StorePath::temporary_named(&package.store_name()).inside();
    let env = build_env(lab, package, seed, built, &deps, searched, inside)?;
    let description = Description { env };
    // A package that stays at its build's path is known to its dependents by that path, so what's
    // done to it after its build is part of its key.
    let settled = (!content_addressed(package)).then(crate::settle::rules);
    let described = description.described(&recipe, &deps, built, settled);
    let mut built_from = recipe;
    built_from.push(description.part());
    if let Some(rules) = settled {
        built_from.push(format!("settled {rules}").into_bytes());
    }
    let out = package_key("build", &built_from, &deps, |dep| built.reference(&dep.id))
        .named(&package.store_name());
    let record = PackageRecord {
        key: out.hash().to_owned(),
        described,
        text: serde_json::json!({
            "kind": "package",
            "id": package.id,
            // A styled package as its recipe was written and what its style made, as in its key.
            "script": package.unstyled.as_ref().map_or(&package.script, |recipe| &recipe.script),
            "made": package.record,
            "sources": source_hashes,
            "deps": deps
                .iter()
                .map(|dep| (dep.id.clone(), built.paths[&dep.id].hash().to_owned()))
                .collect::<BTreeMap<_, _>>(),
        }),
    };
    built.records.insert(package.id.clone(), record);
    built.paths.insert(package.id.clone(), out.clone());
    built.temporary.insert(package.id.clone(), out.clone());
    built.closures.insert(package.id.clone(), closure.clone());
    built.requirements.remove(&package.id);
    if !package.indexes.is_empty() {
        built
            .indexes
            .insert(package.id.clone(), package.indexes.clone());
    }
    if !package.search_paths.is_empty() {
        built
            .search_paths
            .insert(package.id.clone(), package.search_paths.clone());
    }
    built.providers.insert(
        package.id.clone(),
        requires::Provider {
            deps: deps
                .iter()
                .filter(|dep| dep.view)
                .map(|dep| dep.id.clone())
                .collect(),
            propagates: package.propagates.clone(),
            private: package.propagate_private,
        },
    );

    // A dry run takes no lock: it waits for no build, and what another one is making counts as
    // missing until it's done.
    let lock = if DRY.with(std::cell::Cell::get) {
        None
    } else {
        Some(build_lock(lab, &out, &package.id)?)
    };
    let done = lab.work.join("done").join(out.hash());
    let moved = content_addressed(package);
    let fixed = crate::fixup::fixed_record(lab, &out, moved);
    let rules = if moved {
        &crate::fixup::rules()[..16]
    } else {
        "built"
    };
    if collected(&out, rules, &fixed) {
        return Ok(Begun::Missing(BTreeSet::new()));
    }
    // A moved package's record names its outputs, so an empty one was cut short as the power went.
    let recorded = || fs::metadata(&fixed).is_ok_and(|record| !moved || record.len() > 0);
    // Read once the key is ours: a build that waited finds what the other one made.
    if !again && !recorded() && !discard_unfinished(lab, &out, lock.is_some())? {
        return Ok(Begun::Missing(closure));
    }
    if !again && (recorded() || crate::cache::fetch(lab, &out, rules, &fixed)?) {
        if moved {
            let address = fs::read_to_string(&fixed).map_err(with_path(&fixed))?;
            remember_outputs(built, package, &address);
        }
        // Recorded as built, as an image's records say of what built it, but not known: what
        // dependents' keys read of it comes from a cache's trace, or it's built.
        if readable(lab, built, &package.id)
            || (crate::cache::fetch(lab, &out, rules, &fixed)? && readable(lab, built, &package.id))
        {
            crate::collect::touch(&fixed);
            return Ok(Begun::Built);
        }
    }
    let Some(lock) = lock else {
        return Ok(Begun::Missing(closure));
    };
    if FETCH_ONLY.load(Ordering::Relaxed) {
        return Err(format!(
            "no cache this machine trusts has `{}`, and nothing is built here for it",
            package.id
        ));
    }
    // Only a build runs the seed, so a machine that fetches everything never needs it.
    seed::prepare(lab)?;
    // What it builds with is in the store, though its key only needed what a cache traced of it.
    for path in &closure {
        crate::cache::materialize(lab, path)?;
    }
    // Built before but fixed up by other rules, its build's own output is fixed up again.
    let from_raw = !again && done.exists() && raw_output(lab, &out).is_file();
    // A package planned from its lock is styled now that it builds, and must make what the lock
    // records.
    let styled;
    let package = match &package.unstyled {
        Some(recipe) if package.planned && !from_raw => {
            let styles = styles(repository)?;
            styled = style_now(lab, repository, &styles, sources, (**recipe).clone())?;
            if styled.record != package.record {
                return Err(format!(
                    "`{}`'s style made something other than what its lock records from the same \
                     style and source: the style doesn't make the same thing twice, or this wrath's \
                     style functions differ from the one that wrote the lock; a grapes recorded by \
                     this wrath, or `wrath dev lint` in a checkout, has it right",
                    package.id
                ));
            }
            &styled
        }
        _ => package,
    };
    let fetched = if from_raw {
        Vec::new()
    } else {
        fetch_all(sources, lab, package)?
    };
    let build_dir = build_dir_of(lab, &out);
    fresh(&build_dir)?;
    fresh(&lab.on_host(&out))?;
    // A build under the same path may make different files, which refer to other paths.
    forget_references(lab, &out)?;
    let src = build_dir.join("src");
    fs::create_dir_all(&src).map_err(with_path(&src))?;
    if !from_raw {
        for (source, path, _) in &fetched {
            let target = match &source.into {
                Some(into) => placed(&build_dir, &src, into)?,
                None => src.clone(),
            };
            if source.file {
                let parent = target.parent().unwrap_or(&src);
                fs::create_dir_all(parent).map_err(with_path(parent))?;
                copy_settled(path, &target)?;
                continue;
            }
            unpack(path, &target)?;
        }
        for name in &package.files {
            let from = recipe_file(repository, &package.origin, name)?;
            let to = placed(&build_dir, &src, name)?;
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent).map_err(with_path(parent))?;
            }
            copy_settled(&from, &to)?;
        }
    }

    let view_dir = lab.work.join("views").join(out.hash());
    remove(&view_dir)?;
    let shown: Vec<(&Dep, Vec<StorePath>)> = deps
        .iter()
        .filter(|dep| dep.view)
        .map(|dep| (dep, built.output_paths(&dep.id)))
        .collect();
    let in_view: Vec<(&str, &StorePath, &[String])> = shown
        .iter()
        .flat_map(|(dep, paths)| {
            paths
                .iter()
                .map(|path| (dep.id.as_str(), path, dep.skip.as_slice()))
        })
        .collect();
    view::compose_skipping(lab, &view_dir, &in_view)?;

    let limits = match &package.silent_for {
        Some(text) => Limits {
            silence: duration(text).map_err(|e| format!("`{}`: silent_for: {e}", package.id))?,
            ..Limits::DEFAULT
        },
        None => Limits::DEFAULT,
    };
    let log = logs_dir(lab).join(format!("{}.log", package.id));
    let view = View { dir: view_dir };
    let step = Step {
        name: package.id.clone(),
        argv: description.argv(&(package.script.clone() + &runs_script(lab, package, built)?)),
        inputs: closure.iter().cloned().collect(),
        output: Some(out.clone()),
        view: Some(view.clone()),
        build_dir: build_dir.clone(),
        log,
        env: description.env(),
        limits,
        links: Vec::new(),
        at: Some((out.clone(), out.temporary())),
    };
    Ok(Begun::Run(Box::new(Pending {
        step,
        out,
        closure,
        view,
        build_dir,
        done: (!again).then_some(done),
        from_raw,
        dep_paths: deps
            .iter()
            .map(|dep| built.paths[&dep.id].clone())
            .collect(),
        lock,
    })))
}

/// The environment a build of `package` runs with, with `deps` built, the search path variables
/// `searched` and the path it sees itself at, `inside`, all of which are known before its key.
fn build_env(
    lab: &Lab,
    package: &Package,
    seed: &StorePath,
    built: &Built,
    deps: &[Dep],
    searched: BTreeMap<String, String>,
    inside: String,
) -> Result<BTreeMap<String, String>, String> {
    let usr_prefix = package.scope != Scope::Runtime;
    let (prefix, dest) = if usr_prefix {
        ("/usr".to_owned(), inside.clone())
    } else {
        (inside.clone(), String::new())
    };
    let real_bin = "/usr/bin";

    let mut rpath_dirs = vec![format!("{inside}/lib")];
    let mut interpreter = format!("{}/{LOADER}", seed.inside());
    for dep in deps.iter().filter(|dep| dep.rpath) {
        let path = built.library_path(&dep.id);
        if dep.skip.iter().any(|skipped| skipped == "lib") {
            continue;
        }
        // The seed may not be unpacked yet, when nothing that runs it has built.
        if dep.id == "seed" || crate::cache::has_dir(lab, path, "lib")? {
            rpath_dirs.push(format!("{}/lib", path.inside()));
        }
        if dep.id == "seed" {
            rpath_dirs.push(format!("{}/{SEED_GCC_LIBS}", path.inside()));
        }
        let loader = LOADER.strip_prefix("lib/").expect("the loader is in lib");
        if crate::cache::has_lib_file(lab, path, loader) {
            interpreter = format!("{}/{LOADER}", path.inside());
        }
    }

    let mut env = BTreeMap::from([
        ("OUT".to_owned(), inside),
        ("PREFIX".to_owned(), prefix),
        ("DEST".to_owned(), dest),
        ("WRATH_ARM".to_owned(), ARM.to_owned()),
        ("WRATH_SEED".to_owned(), seed.inside()),
        ("WRATH_REAL_BIN".to_owned(), real_bin.to_owned()),
        ("WRATH_ARCH".to_owned(), ARCH.to_owned()),
        ("WRATH_OS".to_owned(), OS.to_owned()),
        ("WRATH_TRIPLE".to_owned(), TRIPLE.to_owned()),
        (
            "WRATH_ARCH_NAME".to_owned(),
            package.arch_name()?.to_owned(),
        ),
        ("WRATH_LOADER_NAME".to_owned(), loader_name().to_owned()),
    ]);
    for dep in deps {
        let name = dep.id.replace('-', "_");
        env.insert(format!("WRATH_DEP_{name}"), built.paths[&dep.id].inside());
        env.insert(
            format!("WRATH_LIB_{name}"),
            built.library_path(&dep.id).inside(),
        );
    }
    env.extend(searched);
    // The loader programs built here run with, for recipes that set one themselves, such as for
    // programs a project built elsewhere.
    env.insert("WRATH_LOADER".to_owned(), interpreter.clone());
    let path_var = if package.wrap {
        let wrapper = built
            .paths
            .get("wrapper")
            .ok_or("nothing built the wrapper")?;
        env.insert(
            "WRATH_LINK_FLAGS".to_owned(),
            link_flags(&interpreter, &rpath_dirs),
        );
        if let Some(gcc) = deps.iter().find(|dep| dep.id == "gcc") {
            env.insert(
                "WRATH_COMPILE_FLAGS".to_owned(),
                compile_flags(&built.paths[&gcc.id]),
            );
        }
        format!("{}/bin:{real_bin}", wrapper.inside())
    } else {
        real_bin.to_owned()
    };
    env.insert("PATH".to_owned(), path_var);
    Ok(env)
}

/// How a build runs, for its key and its sandbox alike, so neither has anything the other hasn't:
/// the script around the recipe's, its variables and the sandbox. How many jobs it may run is
/// left to the machine, and a build mustn't depend on it. The recipe's own script is in the key
/// with the rest of the recipe, or as the digest of what its style made, which the build checks
/// before it runs.
struct Description {
    env: BTreeMap<String, String>,
}

impl Description {
    /// What the key has of it.
    fn part(&self) -> Vec<u8> {
        let Self { env } = self;
        let around = wrapped("$WRATH_SCRIPT");
        format!("step {around:?} {env:?} {}", sandbox::fixed()).into_bytes()
    }

    /// What a key was worked out from, in parts a plan can compare to say why a package builds
    /// again: its recipe, what each dependency is, each variable, the sandbox, the script around
    /// the recipe's and what's done to it after its build, each by a short digest where it's long.
    fn described(
        &self,
        recipe: &[Vec<u8>],
        deps: &[Dep],
        built: &Built,
        settled: Option<&str>,
    ) -> serde_json::Value {
        let short = |bytes: &[u8]| store::hex(&sha2::Sha256::digest(bytes))[..16].to_owned();
        let mut whole = sha2::Sha256::new();
        for part in recipe {
            whole.update((part.len() as u64).to_le_bytes());
            whole.update(part);
        }
        let deps: BTreeMap<&str, String> = deps
            .iter()
            .map(|dep| (dep.id.as_str(), built.reference(&dep.id)))
            .collect();
        let env: BTreeMap<&String, String> = self
            .env
            .iter()
            .map(|(name, value)| (name, short(value.as_bytes())))
            .collect();
        serde_json::json!({
            "recipe": store::hex(&whole.finalize())[..16],
            "deps": deps,
            "env": env,
            "sandbox": sandbox::fixed(),
            "around": short(wrapped("$WRATH_SCRIPT").as_bytes()),
            "settled": settled,
        })
    }

    /// What the sandbox runs for the recipe's `script`.
    fn argv(&self, script: &str) -> Vec<String> {
        vec!["/bin/sh".to_owned(), "-euc".to_owned(), wrapped(script)]
    }

    /// The variables the sandbox runs with, with as many jobs as this machine gives a build.
    fn env(&self) -> BTreeMap<String, String> {
        let mut env = self.env.clone();
        env.insert("NPROC".to_owned(), Identity::current().jobs.to_string());
        env
    }
}

/// The script a build runs: the recipe's, from the source, and what a `/usr` prefix installed
/// moved up into the package.
fn wrapped(script: &str) -> String {
    format!(
        "cd /build/src\n{script}\ncd /build\n\
         if [ -d \"$OUT/usr\" ]; then cp -a \"$OUT/usr/.\" \"$OUT/\"; rm -rf \"$OUT/usr\"; fi\n\
         {STRIP}"
    )
}

/// Removes debug information from what the build made, which otherwise records the compiler's
/// include directories and keeps the whole compiler referenced. It's the build's own `strip`, so
/// which one it is is in the build's key. Only ELF files are stripped, picked by their first four
/// bytes with bash's own `read` so no process runs per file: `strip` would also take archives
/// and PE files such as boot loader stubs. A read-only file is made writable only while it's
/// stripped.
const STRIP: &str = r#"
if command -v strip >/dev/null && command -v find >/dev/null && command -v xargs >/dev/null &&
  command -v bash >/dev/null; then
  find "$OUT" -type f ! -perm -u+w -print0 > /build/read-only
  xargs -0r chmod u+w < /build/read-only
  find "$OUT" -type f -print0 | ELF=$(printf '\177ELF') LC_ALL=C bash -c '
    while IFS= read -r -d "" file; do
      magic=
      IFS= read -r -N 4 magic < "$file" || true
      if [ "$magic" = "$ELF" ]; then printf "%s\0" "$file"; fi
    done' | xargs -0r strip --strip-debug 2>/dev/null || true
  xargs -0r chmod u-w < /build/read-only
fi
"#;

/// A build worked out and ready for its sandbox, which needs nothing shared to run.
pub(crate) struct Pending {
    pub(crate) step: Step,
    out: StorePath,
    closure: BTreeSet<StorePath>,
    view: View,
    build_dir: PathBuf,
    /// Its record, written once it's built, unless it's built again only to be looked at.
    done: Option<PathBuf>,
    /// Built before, so what it made is put back instead of running its sandbox.
    from_raw: bool,
    dep_paths: Vec<StorePath>,
    lock: fs::File,
}

/// What working out a build found: that it's built already, or what to run.
pub(crate) enum Begun {
    Built,
    Run(Box<Pending>),
    /// Neither in the store nor in a cache, in a dry run, which builds nothing; with what its
    /// build would build with.
    Missing(BTreeSet<StorePath>),
}

thread_local! {
    static DRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` as a dry run: a package [`begin`] finds neither in the store nor in a cache's trace is
/// [`Begun::Missing`] instead of built. Traces are still fetched.
pub(crate) fn dry_run<T>(f: impl FnOnce() -> T) -> T {
    DRY.with(|dry| dry.set(true));
    let result = f();
    crate::progress::clear();
    DRY.with(|dry| dry.set(false));
    result
}

/// A build a cache may hold: its key, fix-up rules and where its fix-up record goes.
pub(crate) type Wanted = (StorePath, String, PathBuf);

thread_local! {
    static COLLECTING: std::cell::RefCell<Option<Vec<Wanted>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `f` as a dry run that asks no cache: [`begin`] stops once it has a package's key, and
/// what it would have asked the caches for, not here yet, is returned.
pub(crate) fn collect_wanted(f: impl FnOnce()) -> Vec<Wanted> {
    COLLECTING.with(|collecting| collecting.replace(Some(Vec::new())));
    dry_run(f);
    COLLECTING
        .with(|collecting| collecting.take())
        .unwrap_or_default()
}

/// Whether [`collect_wanted`] is running, noting `out` for it when it isn't here yet.
fn collected(out: &StorePath, rules: &str, fixed: &Path) -> bool {
    COLLECTING.with(|collecting| {
        let mut collecting = collecting.borrow_mut();
        let Some(wanted) = collecting.as_mut() else {
            return false;
        };
        // Two variants may share a key, and a build is asked about once.
        if !fixed.exists() && !wanted.iter().any(|(_, _, already)| already == fixed) {
            wanted.push((out.clone(), rules.to_owned(), fixed.to_path_buf()));
        }
        true
    })
}

/// Builds `package`: works it out, runs its sandbox, and checks what it made.
fn build_package(
    lab: &Lab,
    repository: &Path,
    package: &Package,
    seed: &StorePath,
    sources: &mut Sources,
    built: &mut Built,
    again: bool,
) -> Result<Option<Prepared>, String> {
    match begin(lab, repository, package, seed, sources, built, again)? {
        Begun::Built => Ok(None),
        Begun::Run(pending) => {
            let outcome = run(lab, &pending)?;
            end(lab, package, *pending, &outcome, built).map(Some)
        }
        Begun::Missing(_) => Err(format!("`{}` was reached in a dry run", package.id)),
    }
}

/// Runs the sandbox of `pending`, or for a build made before, puts back what it made.
pub(crate) fn run(lab: &Lab, pending: &Pending) -> Result<sandbox::Outcome, String> {
    if !pending.from_raw {
        let outcome = sandbox::run_shown(lab, &pending.step, Some(("build", "built")))?;
        keep_found(
            &pending.step.build_dir,
            &pending.step.log.with_extension("configure"),
        );
        // Kept here, outside anything a caller holds: compressing a big package takes a while.
        if outcome.status == Status::Passed && pending.done.is_some() {
            keep_raw_output(lab, &pending.out)?;
        }
        return Ok(outcome);
    }
    eprintln!("  fix    {}", pending.step.name);
    put_back_raw_output(lab, &pending.out)?;
    Ok(sandbox::Outcome {
        name: pending.step.name.clone(),
        status: Status::Passed,
        exit_code: Some(0),
        milliseconds: 0,
    })
}

/// Files configure steps leave that say what they found and decided.
const FOUND: &[&str] = &["config.log", "config.h", "CMakeCache.txt", "meson-log.txt"];

/// Keeps what a build's configure steps found in `to`, by where in the build tree, so a build
/// that fails or comes out different can be looked into after its tree is gone.
fn keep_found(build_dir: &Path, to: &Path) {
    let _ = remove(to);
    let files = crate::fixup::files_under(build_dir).unwrap_or_default();
    // A link by one of these names is the build's own, and may point anywhere.
    let found = files.iter().filter(|file| {
        !file.is_symlink()
            && file
                .file_name()
                .is_some_and(|name| FOUND.iter().any(|f| name == *f))
    });
    for file in found {
        let kept = to.join(file.strip_prefix(build_dir).unwrap_or(file));
        if let Some(parent) = kept.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = whole::draft::copy(file, kept);
    }
}

/// Where what the build at `out` made is kept, as it came out of its sandbox.
pub(crate) fn raw_output(lab: &Lab, out: &StorePath) -> PathBuf {
    lab.work.join("raw").join(format!("{}.tar.zst", out.hash()))
}

/// Keeps what the build at `out` made, compressed, in [`raw_output`].
fn keep_raw_output(lab: &Lab, out: &StorePath) -> Result<(), String> {
    let raw = raw_output(lab, out);
    let dir = raw.parent().expect("raw outputs are in a directory");
    fs::create_dir_all(dir).map_err(with_path(dir))?;
    let partial = raw.with_extension(format!("partial{}", std::process::id()));
    run_host(
        Command::new("tar")
            .args(["--zstd", "--create", "--sort=name", "--numeric-owner"])
            .arg("--file")
            .arg(&partial)
            .arg("--directory")
            .arg(lab.on_host(out))
            .arg("."),
        &format!("keeping what {} built", out.hash()),
    )?;
    whole::file(&partial, &raw).map_err(with_path(&raw))
}

/// Puts what the build at `out` made back at its path, as [`keep_raw_output`] kept it.
fn put_back_raw_output(lab: &Lab, out: &StorePath) -> Result<(), String> {
    let raw = raw_output(lab, out);
    let dir = lab.on_host(out);
    fs::create_dir_all(&dir).map_err(with_path(&dir))?;
    run_host(
        Command::new("tar")
            .args([
                "--zstd",
                "--extract",
                "--preserve-permissions",
                "--numeric-owner",
            ])
            .arg("--file")
            .arg(&raw)
            .arg("--directory")
            .arg(&dir),
        &format!("unpacking {}", raw.display()),
    )
}

/// Removes what builds made, kept to be fixed up again, once nothing fixed up from it is in the
/// store any more, with the records of it; with `all`, what packages still in the store were made
/// from too, which a change of rules then builds again. Records of what a system in the store was
/// built with stay, as keys are worked out from them. Returns how many went.
pub fn forget_raw_outputs(lab: &Lab, all: bool) -> Result<usize, String> {
    let fixed = lab.work.join("fixed");
    let mut records: Vec<(String, String)> = Vec::new();
    for entry in fs::read_dir(&fixed).into_iter().flatten() {
        let entry = entry.map_err(with_path(&fixed))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let text = fs::read_to_string(entry.path()).map_err(with_path(&entry.path()))?;
        records.push((name, text));
    }
    let in_store = |hash: &str| lab.on_host(&StorePath::from_hash(hash)).exists();
    let mut kept: BTreeSet<String> = BTreeSet::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (name, text) in &records {
        // The rules come last, after the build's path, whose name has dashes of its own.
        let Some((out, _)) = name.rsplit_once('-') else {
            continue;
        };
        seen.insert(out.to_owned());
        let hashes: Vec<&str> = text
            .split(' ')
            .filter_map(|part| part.split_once('=').map(|(_, hash)| hash))
            .collect();
        // An empty record is a package that stayed at its build's path.
        let used = if hashes.is_empty() {
            in_store(out)
        } else {
            hashes.iter().any(|hash| in_store(hash))
        };
        if used {
            kept.insert(out.to_owned());
        }
    }
    // What a build made whose fix-up never finished has no record, and nothing uses it.
    let raw_dir = lab.work.join("raw");
    for entry in fs::read_dir(&raw_dir).into_iter().flatten() {
        let entry = entry.map_err(with_path(&raw_dir))?;
        if let Some(out) = entry.file_name().to_string_lossy().strip_suffix(".tar.zst") {
            seen.insert(out.to_owned());
        }
    }
    let of_systems = crate::records::of_systems(lab)?;
    let mut forgotten = 0;
    for out in &seen {
        let used = kept.contains(out);
        if used && !all {
            continue;
        }
        let raw = raw_output(lab, &StorePath::from_hash(out));
        if raw.exists() {
            fs::remove_file(&raw).map_err(with_path(&raw))?;
            forgotten += 1;
        }
        let done = lab.work.join("done").join(out);
        if done.exists() {
            fs::remove_file(&done).map_err(with_path(&done))?;
        }
        if used {
            continue;
        }
        let prefix = format!("{out}-");
        for (name, _) in records
            .iter()
            .filter(|(name, _)| name.starts_with(&prefix) && !of_systems.contains(name))
        {
            let record = fixed.join(name);
            fs::remove_file(&record).map_err(with_path(&record))?;
        }
    }
    Ok(forgotten)
}

/// Checks what the sandbox of `pending` made, and readies it to be placed.
pub(crate) fn end(
    lab: &Lab,
    package: &Package,
    pending: Pending,
    outcome: &sandbox::Outcome,
    built: &Built,
) -> Result<Prepared, String> {
    let Pending {
        step,
        out,
        closure,
        view,
        build_dir,
        done,
        from_raw,
        dep_paths,
        lock,
    } = pending;
    if outcome.status != Status::Passed {
        let hint = fs::read_to_string(&step.log)
            .ok()
            .and_then(|text| missing_in(&text))
            .map(|missing| format!("\n  hint: {}", failure_hint(lab, built, &missing)))
            .unwrap_or_default();
        return Err(format!(
            "`{}` {:?} after {} s, see {}{hint}",
            package.id,
            outcome.status,
            outcome.milliseconds / 1000,
            step.log.display()
        ));
    }
    // What the build made was kept as it is by `run`, so a change in what's done after it never
    // needs it built again.
    if let Some(done) = done.filter(|_| !from_raw) {
        if let Some(dir) = done.parent() {
            fs::create_dir_all(dir).map_err(with_path(dir))?;
        }
        whole::write(&done, "").map_err(with_path(&done))?;
    }
    Ok(Prepared {
        out,
        closure,
        view,
        env: step.env,
        limits: step.limits,
        build_dir,
        dep_paths,
        _lock: lock,
    })
}

/// Where `out` is built. It's there before any of `out` is, and goes once `out` has its record of
/// being built.
fn build_dir_of(lab: &Lab, out: &StorePath) -> PathBuf {
    lab.work.join("build").join(out.hash())
}

/// Removes what a build of `out` that was cut short left, for an `out` with no record of being
/// built: part of it would pass for what a cache says it has. `locked` says the caller has its
/// lock. Without it, returns false when another build is making it, and leaves that alone.
fn discard_unfinished(lab: &Lab, out: &StorePath, locked: bool) -> Result<bool, String> {
    let build_dir = build_dir_of(lab, out);
    if !build_dir.exists() {
        return Ok(true);
    }
    let lock = if locked {
        None
    } else {
        fs::File::open(lock_file(lab, out)).ok()
    };
    if lock.as_ref().is_some_and(|lock| lock.try_lock().is_err()) {
        return Ok(false);
    }
    // The build directory goes last, since it's what says the rest isn't finished.
    remove(&lab.on_host(out))?;
    remove(&build_dir)?;
    Ok(true)
}

fn lock_file(lab: &Lab, out: &StorePath) -> PathBuf {
    lab.work.join("locks").join(out.hash())
}

/// The lock on building `out`, waiting for another build of it to finish first. Two builds of one
/// key would share a build directory and a temporary path, and wreck each other.
fn build_lock(lab: &Lab, out: &StorePath, id: &str) -> Result<fs::File, String> {
    let dir = lab.work.join("locks");
    fs::create_dir_all(&dir).map_err(with_path(&dir))?;
    let path = lock_file(lab, out);
    let lock = whole::draft::create(&path).map_err(with_path(&path))?;
    if lock.try_lock().is_err() {
        crate::progress::clear();
        eprintln!("  wait   {id}, which another build is building");
        lock.lock().map_err(with_path(&path))?;
    }
    Ok(lock)
}

/// What the compiler wrapper adds to every compile with the store's `gcc`: its own headers' paths
/// in `__FILE__`, such as libstdc++'s in its assertion messages, read as `/usr/include`, so a
/// program doesn't refer to the whole compiler.
fn compile_flags(gcc: &StorePath) -> String {
    format!("-fmacro-prefix-map={}/include=/usr/include", gcc.inside())
}

/// What the compiler wrapper adds when it links: the interpreter and run paths a program needs to
/// run from the store, and relocations made read-only once they're resolved at start (`relro`,
/// `now`), so they can't be overwritten later. The run path is the old kind, which the libraries a
/// program loads search too: glibc finds `libgcc_s` there when a thread exits.
fn link_flags(interpreter: &str, rpath_dirs: &[String]) -> String {
    let mut flags = vec![
        format!("-Wl,--dynamic-linker={interpreter}"),
        "-Wl,-z,relro".to_owned(),
        "-Wl,-z,now".to_owned(),
        "-Wl,--disable-new-dtags".to_owned(),
    ];
    flags.extend(rpath_dirs.iter().map(|dir| format!("-Wl,-rpath,{dir}")));
    flags.join(" ")
}

/// Where the store paths a store path refers to are recorded, beside the store (decision 0021).
pub(crate) fn references_record(lab: &Lab, path: &StorePath) -> PathBuf {
    lab.work.join("refs").join(path.hash())
}

/// Forgets what `path` refers to, for a path about to be built again.
fn forget_references(lab: &Lab, path: &StorePath) -> Result<(), String> {
    let record = references_record(lab, path);
    match fs::remove_file(&record) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(with_path(&record)(error))
        }
        _ => Ok(()),
    }
}

/// The store paths `path` refers to, other than itself. A store path never changes, so they're
/// recorded the first time they're found and read from the record afterwards.
pub fn references_of(lab: &Lab, path: &StorePath) -> Result<Vec<StorePath>, String> {
    static RECORDED: Memo<PathBuf, Vec<StorePath>> = Memo::new();
    let record = references_record(lab, path);
    // A record that can't be read is only a scan to do again.
    let read = RECORDED.get(&record, std::slice::from_ref(&record), || {
        let text = fs::read_to_string(&record).map_err(with_path(&record))?;
        let found = others(lab, path, text.lines());
        Ok(found.iter().map(|e| StorePath::from_hash(e)).collect())
    });
    if let Ok(found) = read {
        return Ok(Vec::clone(&found));
    }
    let scanned = references(&lab.on_host(path))?;
    let found = others(lab, path, scanned.keys().map(String::as_str));
    let text: String = found.iter().map(|hash| format!("{hash}\n")).collect();
    // A record that can't be written is only a scan to do again next time.
    if let Some(parent) = record.parent()
        && fs::create_dir_all(parent).is_ok()
    {
        let _ = whole::write(&record, &text);
    }
    Ok(found
        .iter()
        .map(|hash| StorePath::from_hash(hash))
        .collect())
}

/// The entries `found` names, each [`resolved`] once, other than `path` itself.
fn others<'a>(lab: &Lab, path: &StorePath, found: impl Iterator<Item = &'a str>) -> Vec<String> {
    let entries: BTreeSet<String> = found
        .map(|entry| resolved(lab, entry))
        .filter(|entry| entry != path.hash())
        .collect();
    entries.into_iter().collect()
}

/// The store entry `entry` names. Where a name ends is a guess in a binary: a compiler may copy a
/// path with overlapping stores, so the bytes read on past its end, as `…-glibc-2.422.42/lib`
/// does, or the overlap is read twice inside it, as `…-gstreamer-amer-1.28.9/lib`. The hash is
/// certain, so a name nothing has becomes the longest shorter one with the same hash that the
/// store or a cache has, with one repeat taken out if it takes that.
fn resolved(lab: &Lab, entry: &str) -> String {
    let there = |name: &str| {
        let path = StorePath::from_hash(name);
        lab.on_host(&path).exists() || crate::cache::traced(lab, &path).is_some()
    };
    let shortened = |name: &str| {
        (store::HASH_LENGTH + 2..=name.len())
            .rev()
            .filter(|end| name.is_char_boundary(*end))
            .map(|end| &name[..end])
            .find(|name| there(name))
            .map(str::to_owned)
    };
    if let Some(name) = shortened(entry) {
        return name;
    }
    let bytes = entry.as_bytes();
    for start in store::HASH_LENGTH..bytes.len() {
        for length in 1..=(bytes.len() - start) / 2 {
            if bytes[start..start + length] != bytes[start + length..start + 2 * length] {
                continue;
            }
            let once = [&bytes[..start], &bytes[start + length..]].concat();
            if let Some(name) = shortened(&String::from_utf8_lossy(&once)) {
                return name;
            }
        }
    }
    entry.to_owned()
}

/// The store paths `dir` refers to, with one file referring to each.
pub fn references(dir: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut found = BTreeMap::new();
    let finder = memmem::Finder::new(b"/wrath/store/");
    scan(dir, dir, &finder, &mut found)?;
    Ok(found)
}

fn note(
    bytes: &[u8],
    finder: &memmem::Finder<'_>,
    file: &Path,
    found: &mut BTreeMap<String, PathBuf>,
) {
    for at in finder.find_iter(bytes) {
        let start = at + "/wrath/store/".len();
        if let Some(length) = store::entry_length(&bytes[start..]) {
            let entry = String::from_utf8_lossy(&bytes[start..start + length]).into_owned();
            found.entry(entry).or_insert_with(|| file.to_path_buf());
        }
    }
}

fn scan(
    root: &Path,
    dir: &Path,
    finder: &memmem::Finder<'_>,
    found: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(with_path(dir))? {
        let entry = entry.map_err(with_path(dir))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(with_path(&path))?;
        let relative = path.strip_prefix(root).unwrap_or(&path);
        if kind.is_dir() {
            scan(root, &path, finder, found)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&path).map_err(with_path(&path))?;
            note(
                target.as_os_str().as_encoded_bytes(),
                finder,
                relative,
                found,
            );
        } else {
            let bytes = fs::read(&path).map_err(with_path(&path))?;
            note(&bytes, finder, relative, found);
        }
    }
    Ok(())
}

/// Everything `start` needs at run time, going by the paths its files mention, each brought into
/// the store from the cache that traced it when it isn't there yet.
pub fn runtime_closure(lab: &Lab, start: &StorePath) -> Result<BTreeSet<StorePath>, String> {
    closure_with(lab, start, |path| crate::cache::materialize(lab, path))
}

/// Everything `start` needs at run time, as [`runtime_closure`] finds it, leaving what a cache
/// only traced out of the store.
pub(crate) fn traced_closure(lab: &Lab, start: &StorePath) -> Result<BTreeSet<StorePath>, String> {
    closure_with(lab, start, |_| Ok(()))
}

/// Brings what caches traced of the run-time closures of `starts` into the store all at once, a
/// few paths at a time, rather than one after another as [`runtime_closure`] walks each.
pub(crate) fn fetch_closures<'a>(
    lab: &Lab,
    starts: impl IntoIterator<Item = &'a StorePath>,
) -> Result<(), String> {
    let mut traced = BTreeSet::new();
    for start in starts {
        if !traced.contains(start) {
            traced.extend(traced_closure(lab, start)?);
        }
    }
    crate::cache::materialize_all(lab, &traced)
}

pub(crate) fn closure_with(
    lab: &Lab,
    start: &StorePath,
    visit: impl Fn(&StorePath) -> Result<(), String>,
) -> Result<BTreeSet<StorePath>, String> {
    let mut seen = BTreeSet::new();
    let mut queue = vec![start.clone()];
    visit(start)?;
    while let Some(path) = queue.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        for next in references_of(lab, &path)? {
            visit(&next)?;
            let there = lab.on_host(&next).exists() || crate::cache::traced(lab, &next).is_some();
            if there && !seen.contains(&next) {
                queue.push(next);
            }
        }
    }
    Ok(seen)
}

/// Runs `program` of `package` with only what it refers to in the sandbox: no view and no `/usr`.
pub fn run_alone(
    lab: &Lab,
    package: &StorePath,
    program: &str,
    name: &str,
) -> Result<(Status, String), String> {
    let dir = lab.work.join("alone").join(name);
    fresh(&dir)?;
    let log = dir.join("log");
    let outcome = sandbox::run(
        lab,
        &Step {
            name: name.to_owned(),
            argv: vec![format!("{}/{program}", package.inside())],
            inputs: runtime_closure(lab, package)?.into_iter().collect(),
            output: None,
            view: None,
            build_dir: dir.join("build"),
            log: log.clone(),
            env: BTreeMap::new(),
            limits: Limits::DEFAULT,
            links: Vec::new(),
            at: None,
        },
    )?;
    let text = fs::read_to_string(&log).map_err(with_path(&log))?;
    Ok((outcome.status, text))
}

/// A duration written as a number and a unit: `90s`, `45m` or `3h`.
fn duration(text: &str) -> Result<std::time::Duration, String> {
    let invalid = || format!("`{text}` isn't a duration such as `45m` or `3h`");
    let (number, seconds) = [("s", 1), ("m", 60), ("h", 60 * 60)]
        .into_iter()
        .find_map(|(unit, seconds)| Some((text.strip_suffix(unit)?, seconds)))
        .ok_or_else(invalid)?;
    let count: u64 = number.parse().map_err(|_| invalid())?;
    Ok(std::time::Duration::from_secs(count * seconds))
}

#[cfg(test)]
mod found_tests {
    use super::*;

    #[test]
    fn what_configure_found_is_kept_by_where_it_was_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let (build, to) = (dir.path().join("build"), dir.path().join("gdb.configure"));
        for (file, text) in [
            ("config.log", "top"),
            ("gdb/config.h", "sub"),
            ("gdb/main.o", ""),
        ] {
            fs::create_dir_all(build.join(file).parent().unwrap()).unwrap();
            fs::write(build.join(file), text).unwrap();
        }
        fs::create_dir_all(to.join("old")).unwrap();
        keep_found(&build, &to);
        assert_eq!(fs::read_to_string(to.join("config.log")).unwrap(), "top");
        assert_eq!(fs::read_to_string(to.join("gdb/config.h")).unwrap(), "sub");
        assert!(!to.join("gdb/main.o").exists());
        assert!(
            !to.join("old").exists(),
            "a build replaces what the one before kept"
        );
        // A build that made no tree keeps nothing and fails nothing.
        keep_found(&dir.path().join("gone"), &to);
        assert!(!to.exists());
    }
}

#[cfg(test)]
mod requirement_tests {
    use super::*;

    fn consumer(specs: &str, scope: &str) -> Package {
        let text = format!(
            "[[package]]\nid = \"app\"\nscope = \"{scope}\"\n\
             toolchain = \"seed\"\nscript = \"\"\ndeps = [{specs}]\n"
        );
        toml::from_str::<Recipes>(&text).unwrap().package.remove(0)
    }

    /// gtk brings pango publicly and zlib privately. Nothing is read from disk: what each
    /// brings is already worked out.
    fn built() -> Built {
        let mut built = Built::default();
        for (tag, id) in ["gtk", "pango", "zlib", "cairo"].into_iter().enumerate() {
            let tag = u8::try_from(tag).unwrap();
            built
                .paths
                .insert(id.to_owned(), StorePath::derive("test", &[&[tag]]));
        }
        built.requirements.insert(
            "gtk".to_owned(),
            BTreeMap::from([("pango".to_owned(), false), ("zlib".to_owned(), true)]),
        );
        built
    }

    fn seen(specs: &str) -> Result<Vec<(String, bool)>, String> {
        seen_as(specs, "runtime")
    }

    fn seen_as(specs: &str, scope: &str) -> Result<Vec<(String, bool)>, String> {
        let package = consumer(specs, scope);
        let lab = Lab::new("/nonexistent");
        let deps = with_requirements(&lab, &package, &package.all_deps()?, &mut built())?;
        Ok(deps.into_iter().map(|dep| (dep.id, dep.view)).collect())
    }

    fn ids(seen: &[(String, bool)]) -> Vec<&str> {
        seen.iter().map(|(id, _)| id.as_str()).collect()
    }

    #[test]
    fn a_dependency_brings_all_it_requires_by_default() {
        assert_eq!(ids(&seen("\"gtk\"").unwrap()), ["gtk", "pango", "zlib"]);
    }

    #[test]
    fn public_leaves_private_requirements_out_and_none_brings_nothing() {
        let public = seen(r#"{ id = "gtk", propagate = "public" }"#).unwrap();
        assert_eq!(ids(&public), ["gtk", "pango"]);
        let none = seen(r#"{ id = "gtk", propagate = "none" }"#).unwrap();
        assert_eq!(ids(&none), ["gtk"]);
    }

    #[test]
    fn an_exclusion_leaves_one_out_and_must_name_something_brought() {
        let excluded = seen(r#"{ id = "gtk", exclude = ["zlib"] }"#).unwrap();
        assert_eq!(ids(&excluded), ["gtk", "pango"]);
        assert_eq!(
            seen(r#"{ id = "gtk", exclude = ["cairo"] }"#).unwrap_err(),
            "`app` excludes `cairo` from `gtk`, which doesn't bring it"
        );
    }

    #[test]
    fn what_a_recipe_lists_itself_keeps_how_it_lists_it() {
        let listed = seen(r#"{ id = "zlib", view = false }, "gtk""#).unwrap();
        assert_eq!(
            listed,
            [
                ("zlib".to_owned(), false),
                ("gtk".to_owned(), true),
                ("pango".to_owned(), true)
            ]
        );
    }

    #[test]
    fn what_a_package_needs_only_at_run_time_is_a_dependency_outside_its_view() {
        let text = "[[package]]\nid = \"app\"\nscope = \"runtime\"\ntoolchain = \"seed\"\n\
                    script = \"\"\ndeps = [\"gtk\"]\nruntime_deps = [\"cairo\"]\n";
        let package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        let deps = package.all_deps().unwrap();
        let cairo = deps.iter().find(|dep| dep.id == "cairo").unwrap();
        assert!(!cairo.view && !cairo.rpath);
        let lab = Lab::new("/nonexistent");
        let seen = with_requirements(&lab, &package, &deps, &mut built()).unwrap();
        let ids: Vec<&str> = seen.iter().map(|dep| dep.id.as_str()).collect();
        assert_eq!(ids, ["gtk", "cairo", "pango", "zlib"]);
    }

    #[test]
    fn the_seed_s_libraries_are_in_a_build_s_key_before_it_s_unpacked() {
        let text = "[[package]]\nid = \"m4\"\nscope = \"boot\"\ntoolchain = \"seed\"\n\
                    script = \"\"\ndeps = [\"seed\"]\n";
        let package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        let seed = StorePath::derive("seed", &[b"pinned"]);
        let mut built = built_from_seed(&seed);
        let wrapper = StorePath::derive("wrapper", &[]);
        built.paths.insert("wrapper".to_owned(), wrapper);
        let deps = package.all_deps().unwrap();
        let lab = Lab::new("/nonexistent");
        let env = build_env(
            &lab,
            &package,
            &seed,
            &built,
            &deps,
            BTreeMap::new(),
            String::new(),
        );
        let flags = &env.unwrap()["WRATH_LINK_FLAGS"];
        assert!(
            flags.contains(&format!("-Wl,-rpath,{}/lib ", seed.inside())),
            "{flags}"
        );
    }

    #[test]
    fn a_boot_package_sees_only_what_it_lists() {
        assert_eq!(ids(&seen_as("\"gtk\"", "boot").unwrap()), ["gtk"]);
    }

    #[test]
    fn a_listed_dependency_another_one_brings_is_redundant_unless_written_as_a_table() {
        let lab = Lab::new("/nonexistent");
        let packages = [
            consumer(r#""gtk", "pango", "zlib", "cairo""#, "runtime"),
            consumer(
                r#"{ id = "gtk", propagate = "public" }, "pango", "zlib""#,
                "runtime",
            ),
            consumer(r#""gtk", { id = "pango", rpath = false }"#, "runtime"),
        ];
        let found = redundant_deps(&lab, &mut built(), &packages).unwrap();
        let pairs = |deps: &[Redundant]| -> Vec<String> {
            deps.iter().map(|(dep, by)| format!("{dep}<{by}")).collect()
        };
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(pairs(&found[0].1), ["pango<gtk", "zlib<gtk"]);
        assert_eq!(pairs(&found[1].1), ["pango<gtk"], "zlib is private to gtk");
    }

    #[test]
    fn compiles_name_the_compilers_headers_without_its_store_path() {
        let gcc = StorePath::from_hash("abc").named("gcc-15.2.0");
        assert_eq!(
            compile_flags(&gcc),
            "-fmacro-prefix-map=/wrath/store/abc-gcc-15.2.0/include=/usr/include"
        );
    }

    #[test]
    fn links_are_hardened_and_run_from_the_store() {
        let flags = link_flags("/wrath/store/s/ld.so", &["/wrath/store/a/lib".to_owned()]);
        assert_eq!(
            flags,
            "-Wl,--dynamic-linker=/wrath/store/s/ld.so -Wl,-z,relro -Wl,-z,now \
             -Wl,--disable-new-dtags -Wl,-rpath,/wrath/store/a/lib"
        );
    }

    #[test]
    fn a_packages_scope_and_the_target_are_in_its_key() {
        let parts = |scope: &str| {
            recipe_parts(Path::new("/nonexistent"), &consumer("", scope), &[]).unwrap()
        };
        assert_ne!(parts("runtime"), parts("tool"));
        assert!(parts("runtime").contains(&TARGET.as_bytes().to_vec()));
    }

    #[test]
    fn a_package_naming_itself_with_its_name_cut_apart_stays_whole_and_is_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let package = consumer("", "runtime");
        let out = StorePath::derive("key", &[b"cut"]).named("app");
        let seen = out.temporary();
        let path = format!("{}/lib", seen.inside());
        // The copy's last piece written elsewhere, so what it names can't be read back.
        let cut = format!("{}\0", &path[..path.len() - 6]);
        let root = lab.on_host(&out);
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::create_dir_all(root.join("include")).unwrap();
        fs::write(root.join("lib/libapp.so"), &cut).unwrap();
        fs::write(root.join("include/app.h"), "header\n").unwrap();

        let (outputs, whole) = crate::fixup::place_outputs(&lab, &package, &out).unwrap();

        assert_eq!(outputs.len(), 1, "{outputs:?}");
        assert!(whole.unwrap().starts_with("lib/libapp.so names its path"));
        let placed = fs::read(
            lab.on_host(&outputs[&split::Class::Out])
                .join("lib/libapp.so"),
        );
        let digest = |path: &StorePath| path.hash()[..crate::store::HASH_LENGTH].to_owned();
        let placed = String::from_utf8(placed.unwrap()).unwrap();
        assert!(!placed.contains(&digest(&seen)), "{placed}");
        assert!(
            placed.contains(&digest(&outputs[&split::Class::Out])),
            "{placed}"
        );
    }

    /// A recipe from `extra` added to a plain one with a source, as its key's recipe parts.
    fn parts_with(extra: &str) -> Vec<Vec<u8>> {
        let text = format!(
            "[[package]]\nid = \"app\"\nscope = \"runtime\"\nscript = \"make\"\n\
             sources = [{{ url = \"https://example.org/app.tar.xz\" }}]\n{extra}"
        );
        let package = toml::from_str::<Recipes>(&text).unwrap().package.remove(0);
        recipe_parts(Path::new("/nonexistent"), &package, &["abc123"]).unwrap()
    }

    #[test]
    fn what_changes_a_build_changes_its_key() {
        let plain = parts_with("");
        let changed = |extra: &str| parts_with(extra) != plain;
        assert!(changed("version = \"2\"\n"));
        assert!(changed("whole = true\n"));
        assert!(changed("wrap = false\n"));
        assert!(changed("propagates = [\"zlib\"]\n"));
        // Where the source goes, and whether it's unpacked.
        let text = |source: &str| {
            format!(
                "[[package]]\nid = \"app\"\nscope = \"runtime\"\nscript = \"make\"\n\
                 sources = [{source}]\n"
            )
        };
        let source_parts = |source: &str| {
            let package = toml::from_str::<Recipes>(&text(source))
                .unwrap()
                .package
                .remove(0);
            recipe_parts(Path::new("/nonexistent"), &package, &["abc123"]).unwrap()
        };
        let unpacked = source_parts("{ url = \"https://example.org/a.tar.xz\" }");
        let into = source_parts("{ url = \"https://example.org/a.tar.xz\", into = \"sub\" }");
        let file = source_parts("{ url = \"https://example.org/a.tar.xz\", file = true }");
        assert_ne!(unpacked, into);
        assert_ne!(unpacked, file);
        assert_ne!(into, file);
    }

    #[test]
    fn what_doesnt_change_a_build_leaves_its_key() {
        let plain = parts_with("");
        for extra in [
            "smoke = [\"bin/app --version\"]\n",
            "track = \"2.\"\n",
            "silent_for = \"3h\"\n",
            "check = \"make check\"\n",
        ] {
            assert_eq!(parts_with(extra), plain, "{extra}");
        }
    }

    /// Pinned so a change to what goes into a key can't slip through and rebuild everything. A
    /// change to what goes into keys on purpose updates them with it.
    #[test]
    fn keys_stay_what_they_were() {
        let key = |scope: &str| {
            let text = format!(
                "[[package]]\nid = \"app\"\nversion = \"1.2.3\"\nscope = \"{scope}\"\n\
                 toolchain = \"seed\"\n\
                 script = \"make install\\n\"\n\
                 deps = [\"gtk\", {{ id = \"zlib\", rpath = false }}]\n\
                 sources = [{{ url = \"https://example.org/app.tar.xz\", into = \"sub\" }}]\n"
            );
            let package = toml::from_str::<Recipes>(&text).unwrap().package.remove(0);
            let recipe = recipe_parts(Path::new("/nonexistent"), &package, &["abc123"]).unwrap();
            let deps = package.all_deps().unwrap();
            package_key("build", &recipe, &deps, |dep| format!("ref-{}", dep.id))
                .hash()
                .to_owned()
        };
        assert_eq!(key("runtime"), "1a9cd4e06851f3ef60ee7c04d2bafe237e4217a3");
        assert_eq!(key("boot"), "3777f5a7dc6a2751206c12e5dbe0cefa22947888");
    }

    #[test]
    fn only_a_choice_other_than_the_default_changes_a_key() {
        let key = |specs: &str| {
            let deps = consumer(specs, "runtime").all_deps().unwrap();
            package_key("test", &[], &deps, |dep| dep.id.clone())
        };
        let plain = key("\"gtk\"");
        assert_eq!(
            key(r#"{ id = "gtk", propagate = "all", exclude = [] }"#),
            plain
        );
        assert_ne!(key(r#"{ id = "gtk", propagate = "public" }"#), plain);
        assert_ne!(key(r#"{ id = "gtk", exclude = ["zlib"] }"#), plain);
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    fn repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("project");
        fs::create_dir_all(tree.join("src")).unwrap();
        fs::create_dir_all(tree.join("target")).unwrap();
        fs::write(tree.join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(tree.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(tree.join("target/junk"), "built\n").unwrap();
        fs::create_dir_all(dir.path().join("build")).unwrap();
        dir
    }

    fn fetch_from(dir: &Path, tree: &str, include: &[&str]) -> Result<(PathBuf, String), String> {
        let lab = Lab::new(dir.join("build/work"));
        let mut sources = Sources::load(dir).unwrap();
        let include: Vec<String> = include.iter().map(|s| (*s).to_owned()).collect();
        sources.fetch_tree(&lab, tree, &include)
    }

    fn fetch(dir: &Path, include: &[&str]) -> (PathBuf, String) {
        fetch_from(dir, "project", include).unwrap()
    }

    fn listing(tar: &Path) -> String {
        let output = Command::new("tar").arg("-tf").arg(tar).output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn a_tree_packs_the_same_twice() {
        let dir = repository();
        let (first, hash) = fetch(dir.path(), &["Cargo.toml", "src"]);
        fs::remove_file(&first).unwrap();
        // Times change between checkouts and mustn't change the source.
        let main = dir.path().join("project/src/main.rs");
        Command::new("touch")
            .args(["-d", "2001-01-01"])
            .arg(&main)
            .status()
            .unwrap();
        assert_eq!(fetch(dir.path(), &["Cargo.toml", "src"]).1, hash);
    }

    #[test]
    fn a_changed_file_changes_the_tree() {
        let dir = repository();
        let (_, before) = fetch(dir.path(), &["Cargo.toml", "src"]);
        fs::write(dir.path().join("project/src/main.rs"), "fn main() { }\n").unwrap();
        assert_ne!(fetch(dir.path(), &["Cargo.toml", "src"]).1, before);
    }

    #[test]
    fn a_tree_has_only_what_it_includes_under_one_top_directory() {
        let dir = repository();
        let (tar, _) = fetch(dir.path(), &["Cargo.toml", "src"]);
        assert_eq!(
            listing(&tar),
            "tree/Cargo.toml\ntree/src/\ntree/src/main.rs\n"
        );
    }

    #[test]
    fn a_tree_never_takes_what_was_built_in_it() {
        let dir = repository();
        fs::create_dir_all(dir.path().join("project/src/target")).unwrap();
        fs::write(dir.path().join("project/src/target/x"), "built\n").unwrap();
        let (tar, _) = fetch(dir.path(), &["src"]);
        assert!(!listing(&tar).contains("target"), "{}", listing(&tar));
    }

    #[test]
    fn a_missing_include_is_an_error() {
        let dir = repository();
        let error = fetch_from(dir.path(), "project", &["nothing"]).unwrap_err();
        assert!(error.contains("nothing"), "{error}");
    }

    #[test]
    fn a_tree_reads_nothing_outside_its_repository() {
        let dir = repository();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "s\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("project/out")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret"),
            dir.path().join("project/secret"),
        )
        .unwrap();
        let absolute = outside.path().to_str().unwrap();
        for (tree, include) in [
            (absolute, "secret"),
            ("..", "etc"),
            ("project/..", "project"),
            ("project", "../project/Cargo.toml"),
            ("project/out", "secret"),
            ("project", "secret"),
            ("project", "out"),
        ] {
            let error = fetch_from(dir.path(), tree, &[include]).unwrap_err();
            assert!(error.contains("isn't inside"), "{tree} {include}: {error}");
        }
    }
}

#[cfg(test)]
mod crate_tests {
    use super::*;

    /// The lock of a recipe in `recipes/t.toml`, where a test's pins go.
    fn test_lock() -> Lock {
        Origin::of("t.toml", "t").lock
    }

    #[test]
    fn two_builds_of_one_key_take_turns() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let out = StorePath::derive("build", &[b"app"]);
        let held = build_lock(&lab, &out, "app").unwrap();
        let other = fs::File::open(dir.path().join("locks").join(out.hash())).unwrap();
        assert!(other.try_lock().is_err());
        drop(held);
        // A command another test starts can hold the lock's file for a moment, between forking
        // and running its program, so the lock frees soon after, not at once.
        let freed = (0..200).any(|_| {
            other.try_lock().is_ok() || {
                std::thread::sleep(std::time::Duration::from_millis(5));
                false
            }
        });
        assert!(freed);
    }

    #[test]
    fn a_source_goes_inside_the_source_tree() {
        let with_into = |into: &str| {
            let text = format!(
                "[[package]]\nid = \"app\"\nscope = \"runtime\"\nscript = \"\"\n\
                 sources = [{{ url = \"x\", into = \"{into}\" }}]\n"
            );
            toml::from_str::<Recipes>(&text).unwrap().package.remove(0)
        };
        assert!(with_into("pdf-poppler").check_sources().is_ok());
        assert!(with_into("3rdparty/glad").check_sources().is_ok());
        let error = with_into("../elsewhere").check_sources().unwrap_err();
        assert!(error.contains("outside its source tree"), "{error}");
        assert!(with_into("/etc").check_sources().is_err());
    }

    #[test]
    fn every_recipe_in_the_repository_loads() {
        let repository = grapes_checkout();
        let files = crate::chain::recipe_files(&repository).unwrap();
        assert!(files.len() > 10, "{files:?}");
        for file in files {
            if let Err(e) = load(&repository, &file) {
                panic!("{file}: {e}");
            }
        }
    }
    /// A source archive with a lock in its top directory, as a release tarball has.
    fn archive(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
        let top = dir.join("project-1.0");
        fs::create_dir_all(&top).unwrap();
        for (name, text) in files {
            fs::write(top.join(name), text).unwrap();
        }
        let archive = dir.join("project-1.0.tar");
        let status = Command::new("tar")
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(dir)
            .arg("project-1.0")
            .status()
            .unwrap();
        assert!(status.success());
        archive
    }

    #[test]
    fn the_names_at_the_top_of_a_source_are_listed_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), &[("meson.build", ""), ("Cargo.lock", "")]);
        assert_eq!(top_files(&archive).unwrap(), ["Cargo.lock", "meson.build"]);
        fs::write(&archive, "not an archive any more").unwrap();
        assert_eq!(top_files(&archive).unwrap(), ["Cargo.lock", "meson.build"]);
    }

    #[test]
    fn a_lock_read_from_a_source_once_is_read_again_without_unpacking_it() {
        let dir = tempfile::tempdir().unwrap();
        let go_sum = "filippo.io/edwards25519 v1.1.0/go.mod h1:BxyFTGdWcka3PhytdK4V28tE5=\n";
        let archive = archive(dir.path(), &[("go.sum", go_sum)]);
        assert_eq!(read_in(&archive, "go.sum").unwrap(), go_sum);
        // Sources are kept by their hash, so what was read from one stays true of it.
        fs::write(&archive, "not an archive any more").unwrap();
        assert_eq!(read_in(&archive, "go.sum").unwrap(), go_sum);
        assert!(read_in(&archive, "go.mod").is_err());
    }

    #[test]
    fn a_file_a_source_lacks_is_known_missing_without_unpacking_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), &[("meson_options.txt", "")]);
        let error = read_in(&archive, "meson.options").unwrap_err();
        assert!(error.contains("has no `meson.options`"), "{error}");
        fs::write(&archive, "not an archive any more").unwrap();
        assert_eq!(read_in(&archive, "meson.options").unwrap_err(), error);
    }

    /// An archive of files with no directory around them, as font releases often are.
    fn flat_archive(dir: &Path, names: &[&str]) -> PathBuf {
        let files = dir.join("flat");
        fs::create_dir_all(&files).unwrap();
        for name in names {
            fs::write(files.join(name), name).unwrap();
        }
        let archive = dir.join("flat.tar");
        let status = Command::new("tar")
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(&files)
            .args(names)
            .status()
            .unwrap();
        assert!(status.success());
        archive
    }

    /// A tar of `tree`'s entries, with nothing around them.
    fn packed(tree: &Path, to: &Path) {
        let status = Command::new("tar")
            .arg("-cf")
            .arg(to)
            .arg("-C")
            .arg(tree)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_source_isnt_written_through_a_link_an_earlier_one_left() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let first = dir.path().join("first");
        fs::create_dir(&first).unwrap();
        std::os::unix::fs::symlink(&outside, first.join("d")).unwrap();
        let second = dir.path().join("second");
        fs::create_dir_all(second.join("d")).unwrap();
        fs::write(second.join("d/x"), "x").unwrap();
        let build = dir.path().join("build");
        let target = build.join("src");
        for tree in [&first, &second] {
            let archive = dir.path().join("archive.tar");
            packed(tree, &archive);
            unpack(&archive, &target).unwrap();
        }
        assert!(!outside.join("x").exists());
        assert!(!target.join("d").is_symlink());
        assert_eq!(fs::read_to_string(target.join("d/x")).unwrap(), "x");
        let left: Vec<_> = fs::read_dir(&build).unwrap().collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[test]
    fn what_a_recipe_places_stays_in_its_build_and_follows_no_link() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        let src = build.join("src");
        fs::create_dir_all(&src).unwrap();
        assert_eq!(
            placed(&build, &src, "vendor/a").unwrap(),
            src.join("vendor/a")
        );
        // A style's vendored crates go beside the source tree.
        assert_eq!(
            placed(&build, &src, "../git/smithay").unwrap(),
            build.join("git/smithay")
        );
        for name in ["../..", "../../etc/x", "/etc/x", ".."] {
            let error = placed(&build, &src, name).unwrap_err();
            assert!(error.contains("outside its build"), "{name}: {error}");
        }
        std::os::unix::fs::symlink("/etc", src.join("d")).unwrap();
        for name in ["d/x", "d"] {
            let error = placed(&build, &src, name).unwrap_err();
            assert!(error.contains("a source left the link"), "{name}: {error}");
        }
    }

    #[test]
    fn a_kept_source_goes_by_a_sha256_and_nothing_else() {
        assert!(is_sha256(&"0a".repeat(32)));
        for hash in ["/etc/shadow", "../x", "", &"0A".repeat(32), &"0".repeat(63)] {
            assert!(!is_sha256(hash), "{hash}");
        }
    }

    #[test]
    fn a_source_loses_its_top_directory_when_unpacked() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), &[("meson.build", "project")]);
        let target = dir.path().join("src");
        unpack(&archive, &target).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("meson.build")).unwrap(),
            "project"
        );
    }

    /// A zip at `dir/release.zip` holding `files`, each a path, its text and its mode.
    fn zip_of(dir: &Path, files: &[(&str, &str, u32)]) -> PathBuf {
        use std::io::Write;
        let path = dir.join("release.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        for (name, text, mode) in files {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .unix_permissions(*mode);
            zip.start_file(*name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    #[test]
    fn a_zip_unpacks_as_a_tarball_does_keeping_what_runs_runnable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let files = [
            ("bun-linux-x64/bun", "#!/bin/sh\n", 0o755),
            ("bun-linux-x64/LICENSE", "MIT\n", 0o644),
        ];
        let archive = zip_of(dir.path(), &files);
        assert!(is_zip(&archive));
        let target = dir.path().join("src");
        unpack(&archive, &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("LICENSE")).unwrap(), "MIT\n");
        let mode = fs::metadata(target.join("bun"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "{mode:o}");
        assert_eq!(
            unpack_one(&archive, "LICENSE").unwrap().as_deref(),
            Some("MIT\n")
        );
        assert_eq!(unpack_one(&archive, "Cargo.lock").unwrap(), None);
    }

    #[test]
    fn a_zip_without_a_top_directory_is_unpacked_whole() {
        let dir = tempfile::tempdir().unwrap();
        let archive = zip_of(dir.path(), &[("A.ttf", "a", 0o644), ("B.ttf", "b", 0o644)]);
        let target = dir.path().join("src");
        unpack(&archive, &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("B.ttf")).unwrap(), "b");
        assert_eq!(top_files(&archive).unwrap(), ["A.ttf", "B.ttf"]);
        assert!(!is_zip(&target.join("A.ttf")));
    }

    #[test]
    fn a_source_without_a_top_directory_is_unpacked_whole() {
        let dir = tempfile::tempdir().unwrap();
        let archive = flat_archive(dir.path(), &["A.ttf", "B.ttf"]);
        let target = dir.path().join("src");
        unpack(&archive, &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("A.ttf")).unwrap(), "A.ttf");
        assert_eq!(fs::read_to_string(target.join("B.ttf")).unwrap(), "B.ttf");
    }

    #[test]
    fn the_names_at_the_top_of_a_source_without_a_top_directory_are_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let archive = flat_archive(dir.path(), &["README.md", "A.ttf"]);
        assert_eq!(top_files(&archive).unwrap(), ["A.ttf", "README.md"]);
        assert_eq!(read_in(&archive, "README.md").unwrap(), "README.md");
    }

    #[test]
    fn a_file_an_archive_holds_twice_is_read_as_unpacking_leaves_it() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), &[("Cargo.lock", "version = 3\n")]);
        // As fish's release has it: a newer lock appended to the archive.
        fs::write(dir.path().join("project-1.0/Cargo.lock"), "version = 4\n").unwrap();
        let status = Command::new("tar")
            .arg("-rf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg("project-1.0/Cargo.lock")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            unpack_one(&archive, "Cargo.lock").unwrap().unwrap(),
            "version = 4\n"
        );
        let target = dir.path().join("src");
        unpack(&archive, &target).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("Cargo.lock")).unwrap(),
            "version = 4\n"
        );
    }

    #[test]
    fn the_top_directory_is_found_however_the_archive_lists_it() {
        assert_eq!(top_directory("x-1/\nx-1/a\nx-1/b/c\n"), Some("x-1"));
        // As OpenSSH's release lists it: the directory without its slash.
        assert_eq!(top_directory("x-1\nx-1/a\n"), Some("x-1"));
        assert_eq!(top_directory("x-1/a\nx-1/b\n"), Some("x-1"));
        assert_eq!(top_directory("A.ttf\nB.ttf\n"), None);
        assert_eq!(top_directory("only.ttf\n"), None);
        assert_eq!(top_directory("x-1/a\nx-10/b\n"), None);
        assert_eq!(top_directory("x-1/\nREADME\n"), None);
        assert_eq!(top_directory(""), None);
    }

    #[test]
    fn a_source_of_one_file_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let archive = flat_archive(dir.path(), &["only.ttf"]);
        let target = dir.path().join("src");
        unpack(&archive, &target).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("only.ttf")).unwrap(),
            "only.ttf"
        );
    }

    #[test]
    fn a_source_with_a_hash_must_have_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.crate");
        fs::write(&file, "not the crate\n").unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        let source = Source {
            url: format!("file://{}", file.display()),
            into: None,
            include: Vec::new(),
            sha256: Some("00".repeat(32)),
            integrity: None,
            file: false,
        };
        let error = sources
            .fetch_source(&lab, &source, &test_lock())
            .unwrap_err();
        assert!(error.contains(&"00".repeat(32)), "{error}");
        let right = sha256_of(&file).unwrap();
        let source = Source {
            sha256: Some(right.clone()),
            ..source
        };
        assert_eq!(
            sources.fetch_source(&lab, &source, &test_lock()).unwrap().1,
            right
        );
        // Hashes the recipe carries stay out of its lock.
        assert!(!dir.path().join(test_lock().file).exists());
    }

    #[test]
    fn sources_come_only_over_the_web() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        for url in [
            "scp://host/x.tar.gz",
            "sftp://host/x.tar.gz",
            "dict://localhost:11211/",
            "host:/etc/shadow",
            "git+ssh://git@host/repo#",
            "git+ext::sh -c touch% /tmp/x#",
            "git+-uploadpack=x#",
            "git+host:repo#",
        ] {
            let url = if url.ends_with('#') {
                format!("{url}{}", "0".repeat(40))
            } else {
                url.to_owned()
            };
            let source = Source {
                url,
                into: None,
                include: Vec::new(),
                sha256: Some("00".repeat(32)),
                integrity: None,
                file: false,
            };
            let error = sources
                .fetch_source(&lab, &source, &test_lock())
                .unwrap_err();
            assert!(
                error.contains("over https or http"),
                "{}: {error}",
                source.url
            );
        }
    }

    #[test]
    fn a_known_hash_is_taken_without_fetching() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        let gone = |name: &str| Source {
            url: format!("file://{}/{name}", dir.path().display()),
            into: None,
            include: Vec::new(),
            sha256: None,
            integrity: None,
            file: false,
        };
        let carried = Source {
            sha256: Some("ab".repeat(32)),
            ..gone("a.crate")
        };
        assert_eq!(
            sources.hash_of(&lab, &carried, &test_lock()).unwrap(),
            "ab".repeat(32)
        );
        let pinned = gone("b.tar.gz");
        sources.pins.insert(pinned.url.clone(), "cd".repeat(32));
        assert_eq!(
            sources.hash_of(&lab, &pinned, &test_lock()).unwrap(),
            "cd".repeat(32)
        );
        // Neither known nor there to fetch.
        assert!(
            sources
                .hash_of(&lab, &gone("c.tar.gz"), &test_lock())
                .is_err()
        );
    }

    #[test]
    fn a_git_commit_is_fetched_and_pinned_by_its_tree_but_not_with_local_submodules() {
        let dir = tempfile::tempdir().unwrap();
        let git = |repo: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "protocol.file.allow=always",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let (inner, repo) = (dir.path().join("inner"), dir.path().join("repo"));
        for path in [&inner, &repo] {
            fs::create_dir_all(path).unwrap();
            git(path, &["init", "-q"]);
        }
        fs::write(inner.join("lib.rs"), "inner\n").unwrap();
        git(&inner, &["add", "."]);
        git(&inner, &["commit", "-qm", "inner"]);
        fs::write(repo.join("Cargo.toml"), "[package]\n").unwrap();
        git(
            &repo,
            &["submodule", "add", "-q", inner.to_str().unwrap(), "inner"],
        );
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "one"]);
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        // A submodule on this host could pack the host's own repositories into a source.
        let commit = git(&repo, &["rev-parse", "HEAD"]);
        let local = format!("git+file://{}#{commit}", repo.display());
        assert!(
            sources
                .fetch_source(&lab, &source(local), &test_lock())
                .is_err()
        );
        let commit = git(&inner, &["rev-parse", "HEAD"]);
        let url = format!("git+file://{}#{commit}", inner.display());
        let (path, hash) = sources
            .fetch_source(&lab, &source(url.clone()), &test_lock())
            .unwrap();
        let listing = Command::new("tar").arg("-tf").arg(&path).output().unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout);
        assert!(listing.contains("tree/lib.rs"), "{listing}");
        assert!(!listing.contains(".git/"), "{listing}");
        let lock = fs::read_to_string(dir.path().join(test_lock().file)).unwrap();
        assert!(
            lock.contains(&format!("url = \"{url}\"\nhash = \"{hash}\"")),
            "{lock}"
        );
        // Pinned and kept, it needs the repository no more.
        fs::remove_dir_all(&inner).unwrap();
        assert_eq!(
            sources
                .fetch_source(&lab, &source(url), &test_lock())
                .unwrap()
                .1,
            hash
        );
        let missing = format!("git+file://{}#{}", repo.display(), "0".repeat(40));
        let error = sources
            .fetch_source(&lab, &source(missing), &test_lock())
            .unwrap_err();
        assert!(error.contains(&"0".repeat(40)), "{error}");
    }

    /// What root downloads, clones and unpacks is worked on by a uid of its own, and comes out as
    /// it does for anyone else. Run as root, with `--ignored as_root`.
    #[test]
    #[ignore = "runs as root"]
    fn as_root_sources_are_worked_on_by_a_uid_of_their_own() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        assert!(rustix::process::geteuid().is_root(), "run this as root");
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        let owner = |path: &Path| path.symlink_metadata().unwrap().uid();
        let run = |command: &mut Command| assert!(command.status().unwrap().success());

        let tree = dir.path().join("hello-1.0");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("README"), "hello\n").unwrap();
        let archive = dir.path().join("hello-1.0.tar");
        run(Command::new("tar")
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg("hello-1.0"));
        let url = format!("file://{}", archive.display());
        let (path, _) = sources
            .fetch_source(&lab, &source(url), &test_lock())
            .unwrap();
        assert_eq!(owner(&path), 0);
        let target = dir.path().join("build/src");
        unpack(&path, &target).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("README")).unwrap(),
            "hello\n"
        );
        let unpacker = untrusted::uid(&dir.path().join("build/.src.unpacking")).unwrap();
        assert_eq!(owner(&target.join("README")), unpacker);

        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("lib.rs"), "fn main() {}\n").unwrap();
        let git = |args: &[&str]| {
            let mut command = Command::new("git");
            command
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"]);
            let out = command.args(args).output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        let commit = git(&["rev-parse", "HEAD"]);
        // git reads a repository only as its owner, here the one cloning it.
        let work = lab.work.join(format!("sources/git.{}", std::process::id()));
        let cloner = untrusted::uid(&work).unwrap();
        run(Command::new("chown")
            .arg("-R")
            .arg(format!("{cloner}:{cloner}"))
            .arg(&repo));
        let url = format!("git+file://{}#{commit}", repo.display());
        let (path, hash) = sources
            .fetch_source(&lab, &source(url), &test_lock())
            .unwrap();
        assert_eq!(owner(&path), 0);
        let again = dir.path().join("again.tar");
        pack(&repo, &[".".to_owned()], &[], &again, None).unwrap();
        assert_eq!(sha256_of(&again).unwrap(), hash);
    }

    #[test]
    fn a_git_url_read_as_an_option_or_without_a_commit_hash_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        let ran = dir.path().join("ran");
        let option = format!(
            "git+--upload-pack=touch {}#{}",
            ran.display(),
            "a".repeat(40)
        );
        let error = sources
            .fetch_source(&lab, &source(option), &test_lock())
            .unwrap_err();
        assert!(error.contains("over https or http"), "{error}");
        assert!(!ran.exists());
        for commit in ["main", "--tags", "abc123"] {
            let url = format!("git+https://example.org/repo#{commit}");
            let error = sources
                .fetch_source(&lab, &source(url), &test_lock())
                .unwrap_err();
            assert!(error.contains("names no commit"), "{error}");
        }
    }

    fn source(url: String) -> Source {
        Source {
            url,
            into: None,
            include: Vec::new(),
            sha256: None,
            integrity: None,
            file: false,
        }
    }

    #[test]
    fn downloads_are_kept_by_their_hash_so_like_named_urls_dont_collide() {
        let dir = tempfile::tempdir().unwrap();
        for (sub, text) in [("one", "first\n"), ("two", "second\n")] {
            fs::create_dir_all(dir.path().join(sub)).unwrap();
            fs::write(dir.path().join(sub).join("v1.0.tar.gz"), text).unwrap();
        }
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        let url = |sub: &str| format!("file://{}/{sub}/v1.0.tar.gz", dir.path().display());
        let (first, first_hash) = sources
            .fetch_source(&lab, &source(url("one")), &test_lock())
            .unwrap();
        let (second, second_hash) = sources
            .fetch_source(&lab, &source(url("two")), &test_lock())
            .unwrap();
        assert_ne!(first_hash, second_hash);
        assert_eq!(fs::read_to_string(&first).unwrap(), "first\n");
        assert_eq!(fs::read_to_string(&second).unwrap(), "second\n");
        assert_eq!(first.file_name().unwrap().to_string_lossy(), first_hash);
    }

    #[test]
    fn a_pinned_download_already_kept_isnt_fetched_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.tar.gz");
        fs::write(&file, "x\n").unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        let url = format!("file://{}", file.display());
        let (_, hash) = sources
            .fetch_source(&lab, &source(url.clone()), &test_lock())
            .unwrap();
        fs::remove_file(&file).unwrap();
        let (kept, again) = sources
            .fetch_source(&lab, &source(url), &test_lock())
            .unwrap();
        assert_eq!(
            (again, fs::read_to_string(kept).unwrap()),
            (hash, "x\n".to_owned())
        );
    }

    #[test]
    fn a_web_page_where_a_source_should_be_is_refused_and_not_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("v1.0.tar.gz");
        fs::write(
            &file,
            "\n<!DOCTYPE html>\n<html><title>Sign in</title></html>\n",
        )
        .unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let mut sources = Sources::load(dir.path()).unwrap();
        let url = format!("file://{}", file.display());
        let error = sources
            .fetch_source(&lab, &source(url.clone()), &test_lock())
            .unwrap_err();
        assert_eq!(
            error,
            format!("{url} gave a web page, such as a sign-in or missing-release page")
        );
        assert!(!sources.pins.contains_key(&url));
        let kept = fs::read_dir(lab.work.join("sources")).unwrap().count();
        assert_eq!(kept, 0);
    }
}

#[cfg(test)]
mod variant_tests {
    use super::*;

    fn recipe() -> Package {
        let text = "[[package]]\nid = \"locales\"\nscope = \"runtime\"\ntoolchain = \"seed\"\n\
                    script = \"make\\n\"\n";
        toml::from_str::<Recipes>(text).unwrap().package.remove(0)
    }

    /// A recipe that declares the options its script reads.
    fn with_options() -> Package {
        recipe_from_str(
            "[[package]]\nid = \"locales\"\nscope = \"runtime\"\nscript = \"make\\n\"\n\
             [package.options.locales]\ntype = \"list\"\ndefault = [\"C.UTF-8/UTF-8\"]\n\
             doc = \"Locales to build.\"\n\
             [package.options.small]\ntype = \"bool\"\ndefault = false\ndoc = \"Smaller.\"\n",
        )
    }

    #[test]
    fn a_recipe_starts_its_script_with_the_defaults_of_its_options() {
        assert_eq!(
            with_options().script,
            "export OPTION_locales='C.UTF-8/UTF-8'\nexport OPTION_small='false'\nmake\n"
        );
        assert_eq!(
            recipe().script,
            "make\n",
            "a recipe without options is as written"
        );
    }

    #[test]
    fn a_variant_sets_the_options_it_gives_and_keeps_the_defaults_of_the_rest() {
        let options = serde_json::json!({"locales": ["en_US.UTF-8/UTF-8", "sv_SE.UTF-8/UTF-8"]});
        let variant = with_options()
            .variant("system-locales", options.as_object().unwrap(), &[])
            .unwrap();
        assert_eq!(variant.id, "system-locales");
        assert_eq!(
            variant.script,
            "export OPTION_locales='en_US.UTF-8/UTF-8 sv_SE.UTF-8/UTF-8'\n\
             export OPTION_small='false'\n\
             make\n"
        );
    }

    #[test]
    fn a_value_is_quoted_for_the_shell() {
        let recipe = recipe_from_str(
            "[[package]]\nid = \"x\"\nscope = \"runtime\"\nscript = \"make\\n\"\n\
             [package.options.note]\ntype = \"str\"\ndefault = \"\"\ndoc = \"A note.\"\n",
        );
        let options = serde_json::json!({"note": "it's"});
        let variant = recipe
            .variant("y", options.as_object().unwrap(), &[])
            .unwrap();
        assert_eq!(variant.script, "export OPTION_note='it'\\''s'\nmake\n");
    }

    #[test]
    fn an_option_the_recipe_doesnt_declare_is_refused_with_those_it_does() {
        let options = serde_json::json!({"smal": true});
        let error = with_options()
            .variant("x", options.as_object().unwrap(), &[])
            .unwrap_err();
        assert_eq!(
            error,
            "`locales` has no option `smal`; it has `locales` and `small`"
        );
        let error = recipe()
            .variant("x", options.as_object().unwrap(), &[])
            .unwrap_err();
        assert_eq!(error, "`locales` takes no options");
    }

    #[test]
    fn a_value_of_the_wrong_type_is_refused() {
        for (value, what) in [
            (
                serde_json::json!({"small": "yes"}),
                "`small` is true or false, not \"yes\"",
            ),
            (
                serde_json::json!({"locales": "en_US"}),
                "`locales` is a list, not \"en_US\"",
            ),
            (
                serde_json::json!({"locales": [1]}),
                "`locales` is a list of text, not [1]",
            ),
        ] {
            let error = with_options()
                .variant("x", value.as_object().unwrap(), &[])
                .unwrap_err();
            assert_eq!(error, format!("`locales`'s option {what}"));
        }
    }

    #[test]
    fn a_default_of_the_wrong_type_is_an_error_in_the_recipe() {
        let text = "[[package]]\nid = \"x\"\nscope = \"runtime\"\ntoolchain = \"seed\"\n\
                    script = \"make\\n\"\n\
                    [package.options.small]\ntype = \"bool\"\ndefault = \"no\"\n\
                    doc = \"Smaller.\"\n";
        let error = toml::from_str::<Recipes>(text)
            .unwrap()
            .package
            .remove(0)
            .with_option_defaults()
            .unwrap_err();
        assert_eq!(error, "`x`'s option `small` is true or false, not \"no\"");
    }

    #[test]
    fn patches_apply_in_order_after_the_options_and_need_patch_to_build() {
        let patches = ["--- a/x\n+++ b/x\n".to_owned(), "second\n".to_owned()];
        let variant = recipe()
            .variant("patched", &serde_json::Map::new(), &patches)
            .unwrap();
        assert_eq!(
            variant.script,
            "patch -p1 <<'WRATH_PATCH_0'\n--- a/x\n+++ b/x\nWRATH_PATCH_0\n\
             patch -p1 <<'WRATH_PATCH_1'\nsecond\nWRATH_PATCH_1\n\
             make\n"
        );
        assert!(variant.dep_ids().unwrap().contains(&"patch".to_owned()));
        let plain = recipe()
            .variant("plain", &serde_json::Map::new(), &[])
            .unwrap();
        assert!(!plain.dep_ids().unwrap().contains(&"patch".to_owned()));
        let ids = variant
            .variant("twice", &serde_json::Map::new(), &patches)
            .unwrap();
        let count = ids
            .dep_ids()
            .unwrap()
            .iter()
            .filter(|id| *id == "patch")
            .count();
        assert_eq!(count, 1, "patch is a dependency once");
    }
}

#[cfg(test)]
mod reference_tests {
    use super::*;

    #[test]
    fn references_are_recorded_the_first_time_and_read_from_the_record_after() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let (path, other) = (
            StorePath::derive("test", &[b"a"]),
            StorePath::derive("test", &[b"b"]),
        );
        let root = lab.on_host(&path);
        fs::create_dir_all(root.join("bin")).unwrap();
        let text = format!("#!{0}/bin/sh\n{1}/lib\n", other.inside(), path.inside());
        fs::write(root.join("bin/run"), text).unwrap();
        assert_eq!(
            references_of(&lab, &path).unwrap(),
            std::slice::from_ref(&other)
        );
        fs::remove_file(root.join("bin/run")).unwrap();
        assert_eq!(references_of(&lab, &path).unwrap(), [other]);
        forget_references(&lab, &path).unwrap();
        assert!(references_of(&lab, &path).unwrap().is_empty());
    }

    #[test]
    fn a_name_read_past_its_end_is_the_path_with_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let (path, libc) = (
            StorePath::derive("test", &[b"a"]).named("locale"),
            StorePath::derive("test", &[b"b"]).named("glibc-2.42"),
        );
        fs::create_dir_all(lab.on_host(&libc)).unwrap();
        let root = lab.on_host(&path);
        fs::create_dir_all(root.join("bin")).unwrap();
        // Overlapping copies of `libc`'s path, as a compiler stores it: the name runs on.
        let code = format!(
            "{0}2.42/lib/locale\0{1}/lib\0",
            libc.inside(),
            path.inside()
        );
        fs::write(root.join("bin/locale"), code).unwrap();
        assert_eq!(
            references_of(&lab, &path).unwrap(),
            std::slice::from_ref(&libc)
        );
        // A record written before, with the name as read, says the same.
        let record = references_record(&lab, &path);
        fs::write(&record, format!("{}2.42\n", libc.hash())).unwrap();
        assert_eq!(references_of(&lab, &path).unwrap(), [libc]);
        // Its own path read on is still itself, and a path nothing has stays as found.
        let gone = StorePath::derive("test", &[b"c"]).named("gone");
        fs::write(&record, format!("{}.1\n{}\n", path.hash(), gone.hash())).unwrap();
        assert_eq!(references_of(&lab, &path).unwrap(), [gone]);
    }

    #[test]
    fn a_name_with_its_overlap_read_twice_is_the_path_with_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let (path, gst) = (
            StorePath::derive("test", &[b"a"]).named("player"),
            StorePath::derive("test", &[b"b"]).named("gstreamer-1.28.9"),
        );
        fs::create_dir_all(lab.on_host(&gst)).unwrap();
        let root = lab.on_host(&path);
        fs::create_dir_all(root.join("bin")).unwrap();
        let cut = gst.inside().replace("-gstreamer-", "-gstreamer-amer-");
        fs::write(root.join("bin/player"), format!("{cut}/lib\0")).unwrap();
        assert_eq!(references_of(&lab, &path).unwrap(), [gst]);
    }
}

#[cfg(test)]
mod duration_tests {
    use super::*;

    #[test]
    fn durations_are_a_number_and_a_unit() {
        assert_eq!(duration("90s").unwrap().as_secs(), 90);
        assert_eq!(duration("45m").unwrap().as_secs(), 45 * 60);
        assert_eq!(duration("3h").unwrap().as_secs(), 3 * 60 * 60);
        for bad in ["3", "h", "3d", "", "-1h", "3é"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
    }
}

/// `packages` in an order where each comes after what it depends on, otherwise in the order
/// given. A dependency is either one of them or something `have` says is there already, such as
/// the toolchain.
pub(crate) fn in_order(
    packages: Vec<Package>,
    have: impl Fn(&str) -> bool,
) -> Result<Vec<Package>, String> {
    let ids: BTreeMap<String, usize> = packages
        .iter()
        .enumerate()
        .map(|(index, package)| (package.id.clone(), index))
        .collect();
    let mut needs: Vec<BTreeSet<usize>> = Vec::with_capacity(packages.len());
    for package in &packages {
        let mut deps = BTreeSet::new();
        for dep in package.dep_ids()? {
            match ids.get(&dep) {
                Some(index) => {
                    deps.insert(*index);
                }
                None if have(&dep) => {}
                None => {
                    return Err(format!(
                        "`{}` needs `{dep}`, which no recipe builds",
                        package.id
                    ));
                }
            }
        }
        needs.push(deps);
    }
    let mut placed = vec![false; packages.len()];
    let mut order = Vec::with_capacity(packages.len());
    while order.len() < packages.len() {
        let ready = (0..packages.len())
            .find(|index| !placed[*index] && needs[*index].iter().all(|dep| placed[*dep]))
            .ok_or_else(|| {
                let stuck: Vec<&str> = (0..packages.len())
                    .filter(|index| !placed[*index])
                    .map(|index| packages[index].id.as_str())
                    .collect();
                format!("these packages depend on each other: {}", stuck.join(", "))
            })?;
        placed[ready] = true;
        order.push(ready);
    }
    let mut packages: Vec<Option<Package>> = packages.into_iter().map(Some).collect();
    Ok(order
        .into_iter()
        .filter_map(|index| packages[index].take())
        .collect())
}

#[cfg(test)]
mod order_tests {
    use super::*;

    fn packages(text: &str) -> Vec<Package> {
        toml::from_str::<Recipes>(text).unwrap().package
    }

    fn recipe(id: &str, deps: &str) -> String {
        format!(
            "[[package]]\nid = \"{id}\"\nscope = \"runtime\"\ntoolchain = \"seed\"\n\
             script = \"\"\ndeps = [{deps}]\n"
        )
    }

    #[test]
    fn a_package_comes_after_what_it_needs_wherever_it_was_written() {
        let text = [
            recipe("git", "\"curl\", \"glibc\""),
            recipe("jq", ""),
            recipe("curl", "\"zlib\""),
            recipe("zlib", ""),
        ]
        .concat();
        let ordered = in_order(packages(&text), |id| id == "glibc").unwrap();
        let ids: Vec<&str> = ordered.iter().map(|package| package.id.as_str()).collect();
        assert_eq!(ids, ["jq", "zlib", "curl", "git"]);
    }

    #[test]
    fn a_missing_dependency_or_a_cycle_says_which_packages() {
        let missing = recipe("git", "\"curl\"");
        let error = in_order(packages(&missing), |_| false).unwrap_err();
        assert_eq!(error, "`git` needs `curl`, which no recipe builds");

        let cycle = [recipe("a", "\"b\""), recipe("b", "\"a\""), recipe("c", "")].concat();
        let error = in_order(packages(&cycle), |_| false).unwrap_err();
        assert_eq!(error, "these packages depend on each other: a, b");
    }
}

#[cfg(test)]
mod style_tests {
    use super::*;

    const CARGO: &str = r#"
def build(recipe: Recipe, options: dict[str, typing.Any]) -> dict[str, typing.Any]:
    lock = decode.toml(recipe.read("Cargo.lock"))
    sources = [
        {"url": "https://static.crates.io/crates/%s/%s-%s.crate" % (
            p["name"], p["name"], p["version"]),
         "into": "vendor/%s-%s" % (p["name"], p["version"]), "sha256": p["checksum"]}
        for p in lock["package"] if "checksum" in p
    ]
    return {
        "script": "cargo build %s\n" % " ".join(options["features"]),
        "deps": ["rust-bin"],
        "sources": sources,
    }

style(name = "cargo", locks = ["Cargo.lock"], files = ["Cargo.toml"],
      options = {"features": option(types.list(types.str))}, build = build)
"#;

    const MESON: &str = r#"
def build(recipe: Recipe, options: dict[str, typing.Any]) -> dict[str, typing.Any]:
    return {"script": "meson setup\n", "deps": ["meson"]}

style(name = "meson", files = ["meson.build"], build = build)
"#;

    const LOCK: &str = "[[package]]\nname = \"itoa\"\nversion = \"1.0.15\"\nchecksum = \"abc\"\n";

    fn styles() -> Vec<Style> {
        vec![
            style::load("cargo.star", CARGO).unwrap(),
            style::load("meson.star", MESON).unwrap(),
        ]
    }

    fn recipe(fields: &str) -> Result<Package, String> {
        let text = format!(
            "[[package]]\nid = \"app\"\nversion = \"1.0\"\nscope = \"runtime\"\n\
             toolchain = \"seed\"\n{fields}"
        );
        let mut package = toml::from_str::<Recipes>(&text)
            .map_err(|e| e.to_string())?
            .package
            .remove(0);
        package.check_style(&styles())?;
        Ok(package)
    }

    #[test]
    fn runs_links_the_programs_it_names_and_says_which_it_cant_tell() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let mut built = Built::default();
        for (id, programs) in [
            ("file", &["file"][..]),
            ("gzip", &["gzip", "zcat"]),
            ("busybox", &["file"]),
        ] {
            let path = StorePath::from_hash(&format!("{id}hash"));
            for program in programs {
                let at = lab.on_host(&path).join("bin").join(program);
                fs::create_dir_all(at.parent().unwrap()).unwrap();
                fs::write(at, "").unwrap();
            }
            built.paths.insert(id.to_owned(), path);
        }
        let runs = |runs: &str| {
            let fields = format!(
                "script = \"true\"\nruntime_deps = [\"file\", \"gzip\", \"busybox\"]\n\
                 runs = {runs}\n"
            );
            runs_script(&lab, &recipe(&fields).unwrap(), &built)
        };
        let at = |id: &str, program: &str| {
            format!(
                " {}/bin/{program} $runs/{program}\n",
                built.paths[id].inside()
            )
        };

        let script = runs("[\"file/file\", \"gzip/*\"]").unwrap();
        for (id, program) in [("file", "file"), ("gzip", "gzip"), ("gzip", "zcat")] {
            assert!(script.contains(&at(id, program)), "{script}");
        }
        assert!(script.contains("-DNAME="), "{script}");
        let script = runs("[\"zcat\"]").unwrap();
        assert!(script.contains(&at("gzip", "zcat")) && !script.contains("bin/gzip "));
        assert_eq!(runs("[]").unwrap(), "");

        assert_eq!(
            runs("[\"file\"]").unwrap_err(),
            "`app` runs `file`, which file and busybox each have; name one, as `file/file`"
        );
        assert_eq!(
            runs("[\"ls\"]").unwrap_err(),
            "`app` runs `ls`, which none of its runtime_deps has in `bin`"
        );
        assert_eq!(
            runs("[\"coreutils/ls\"]").unwrap_err(),
            "`app` runs `coreutils/ls`, and `coreutils` isn't one of its runtime_deps"
        );
    }

    fn style(package: Package, top: &[&str]) -> Result<Package, String> {
        let top: Vec<String> = top.iter().map(|name| (*name).to_owned()).collect();
        package.styled_by(&styles(), &|| Ok(top.clone()), &|path| match path {
            "Cargo.lock" => Ok(LOCK.to_owned()),
            other => Err(format!("no {other}")),
        })
    }

    fn named(id: &str, fields: &str) -> Package {
        recipe(fields)
            .map(|package| Package {
                id: id.to_owned(),
                ..package
            })
            .unwrap()
    }

    #[test]
    fn only_the_recipes_a_configuration_reaches_are_styled() {
        let packages = vec![
            named("unused", "[package.cargo]\n"),
            named("tool", "deps = [\"zlib\"]\n[package.cargo]\n"),
            named("zlib", "script = \"make\"\n"),
            named("rust-bin", "script = \"cp\"\n"),
        ];
        let mut styled = Vec::new();
        let found = reached(packages, &["tool"], |package| {
            styled.push(package.id.clone());
            style(package, &["Cargo.lock"])
        })
        .unwrap();
        assert_eq!(styled, ["tool"]);
        let ids: Vec<&str> = found.iter().map(|package| package.id.as_str()).collect();
        // `rust-bin` is reached through what the style adds.
        assert_eq!(ids, ["tool", "zlib", "rust-bin"]);
    }

    #[test]
    fn an_id_no_recipe_has_reaches_nothing() {
        let packages = vec![named("tool", "[package.cargo]\n")];
        let found = reached(packages, &["missing"], |_| panic!("nothing is styled")).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn a_recipe_without_a_script_gets_the_style_its_lock_picks() {
        let package = recipe("deps = [\"pam\"]\n[package.cargo]\nfeatures = [\"x\"]\n").unwrap();
        assert!(package.styled);
        let package = style(package, &["Cargo.lock", "Cargo.toml", "meson.build"]).unwrap();
        assert_eq!(package.script, "cargo build x\n");
        assert_eq!(
            package.dep_ids().unwrap()[..],
            ["pam".to_owned(), "rust-bin".to_owned()]
        );
        assert_eq!(
            package.sources[0].url,
            "https://static.crates.io/crates/itoa/itoa-1.0.15.crate"
        );
        assert_eq!(package.sources[0].sha256.as_deref(), Some("abc"));
    }

    #[test]
    fn a_lock_wins_over_a_build_file_and_without_one_the_build_file_picks() {
        let found = |top: &[&str]| style(recipe("").unwrap(), top).map(|p| p.script);
        assert_eq!(
            found(&["Cargo.lock", "meson.build"]).unwrap(),
            "cargo build \n"
        );
        assert_eq!(found(&["meson.build"]).unwrap(), "meson setup\n");
    }

    #[test]
    fn two_build_files_or_none_ask_for_a_named_style() {
        let found = |top: &[&str]| style(recipe("").unwrap(), top).map(|p| p.script);
        assert_eq!(
            found(&["Cargo.toml", "meson.build"]).unwrap_err(),
            "`app`'s source has a build file for each of cargo and meson: name one with its \
             table, such as `[package.cargo]`"
        );
        assert!(found(&["Makefile"]).unwrap_err().contains("or a `script`"));
        let named = style(
            recipe("[package.meson]\n").unwrap(),
            &["Cargo.toml", "meson.build"],
        );
        assert_eq!(named.unwrap().script, "meson setup\n");
    }

    #[test]
    fn a_recipe_with_a_script_keeps_it() {
        let package = recipe("script = \"make\\n\"\n").unwrap();
        assert!(!package.styled);
    }

    #[test]
    fn style_options_beside_a_script_or_for_two_styles_are_refused() {
        assert_eq!(
            recipe("script = \"make\\n\"\n[package.cargo]\nfeatures = []\n").unwrap_err(),
            "`app` has a script and a build style; a style makes the script"
        );
        assert_eq!(
            recipe("[package.meson]\n[package.cargo]\nfeatures = []\n").unwrap_err(),
            "`app` gives options to more than one style"
        );
        assert_eq!(
            recipe("build = \"meson\"\n").unwrap_err(),
            "`app` has `build`, which is neither a recipe field nor a build style"
        );
        assert_eq!(
            recipe("[package.cmake]\nx = 1\n").unwrap_err(),
            "`app` has `cmake`, which is neither a recipe field nor a build style"
        );
        assert_eq!(
            recipe("scirpt = \"make\"\n").unwrap_err(),
            "`app` has `scirpt`, which is neither a recipe field nor a build style"
        );
    }

    #[test]
    fn a_style_option_of_the_wrong_type_is_an_error_in_the_recipe() {
        let package = recipe("[package.cargo]\nfeatures = \"x\"\n").unwrap();
        let error = style(package, &["Cargo.lock"]).unwrap_err();
        assert!(
            error.starts_with("`app`'s cargo option `features`: "),
            "{error}"
        );
    }
}

#[cfg(test)]
mod style_goldens {
    use super::*;

    #[test]
    fn a_crate_the_project_patches_from_git_is_patched_for_crates_io() {
        let styles = styles(&repository()).unwrap();
        let text = "[[package]]\nid = \"yazi\"\nscope = \"runtime\"\n[package.cargo]\n";
        let mut package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        package.check_style(&styles).unwrap();
        let url = "https://github.com/yazi-rs/ratatui.git";
        let lock = format!(
            "[[package]]\nname = \"ratatui-core\"\nversion = \"0.1.2\"\n\
             source = \"git+{url}?branch=fix#dde5\"\n"
        );
        let manifest = format!("[patch.crates-io]\nratatui-core = {{ git = \"{url}\" }}\n");
        let read = |path: &str| match path {
            "Cargo.lock" => Ok(lock.clone()),
            "Cargo.toml" => Ok(manifest.clone()),
            other => Err(format!("no {other}")),
        };
        let package = package
            .styled_by(&styles, &|| Ok(Vec::new()), &read)
            .unwrap();
        assert!(package.script.contains("echo '[patch.crates-io]'"));
        assert!(!package.script.contains(&format!("[patch.\"{url}\"]")));
    }

    #[test]
    fn a_crate_that_links_a_system_library_brings_it() {
        let styles = styles(&repository()).unwrap();
        let text = "[[package]]\nid = \"atuin\"\nscope = \"runtime\"\ntoolchain = \"seed\"\n\
                    deps = [\"openssl\"]\n[package.cargo]\n";
        let mut package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        package.check_style(&styles).unwrap();
        let lock = "[[package]]\nname = \"openssl-sys\"\nversion = \"0.9.117\"\n\n\
                    [[package]]\nname = \"atuin\"\nversion = \"18.0.0\"\n";
        let read = |_: &str| Ok(lock.to_owned());
        let package = package
            .styled_by(&styles, &|| Ok(Vec::new()), &read)
            .unwrap();
        // Listed once, though the recipe names it too.
        assert_eq!(
            package.dep_ids().unwrap(),
            ["openssl", "rust-bin", "pkgconf"]
        );
        // And builds with it, even where the project asks for its own.
        assert!(package.script.contains("export OPENSSL_NO_VENDOR=\"1\"\n"));
    }

    #[test]
    fn the_cargo_style_patches_in_crates_from_git_found_by_name_in_their_checkout() {
        let styles = styles(&repository()).unwrap();
        let text = "[[package]]\nid = \"niri\"\nscope = \"runtime\"\n[package.cargo]\n";
        let mut package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        package.check_style(&styles).unwrap();
        let lock = "[[package]]\nname = \"smithay\"\nversion = \"0.7.0\"\n\
                    source = \"git+https://github.com/Smithay/smithay.git?rev=ff5f#ff5f\"\n\n\
                    [[package]]\nname = \"drm-extras\"\nversion = \"0.1.0\"\n\
                    source = \"git+https://github.com/Smithay/smithay.git?rev=ff5f#ff5f\"\n";
        let read = |_: &str| Ok(lock.to_owned());
        let package = package
            .styled_by(&styles, &|| Ok(Vec::new()), &read)
            .unwrap();
        assert_eq!(package.sources.len(), 1);
        assert_eq!(
            package.sources[0].url,
            "git+https://github.com/Smithay/smithay.git#ff5f"
        );
        assert_eq!(package.sources[0].into.as_deref(), Some("../git/smithay"));
        assert!(
            package
                .script
                .contains("cargo build --release --offline -j $NPROC\n")
        );
        // The part that finds the crates, run on a checkout laid out as Smithay's is.
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("git/smithay");
        fs::create_dir_all(checkout.join("drm-extras")).unwrap();
        fs::write(
            checkout.join("Cargo.toml"),
            "[package]\nname = \"smithay\"\n\n[workspace]\nmembers = [\"drm-extras\"]\n",
        )
        .unwrap();
        fs::write(
            checkout.join("drm-extras/Cargo.toml"),
            "[package]\nname = \"drm-extras\"\nversion.workspace = true\n",
        )
        .unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join(".cargo")).unwrap();
        let start = package
            .script
            .find("# A crate the lock takes from git")
            .unwrap();
        let end = package.script.find("cargo build").unwrap();
        let output = Command::new("sh")
            .args(["-eu", "-c", &package.script[start..end]])
            .current_dir(&src)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(src.join(".cargo/config.toml")).unwrap(),
            "[patch.\"https://github.com/Smithay/smithay.git\"]\n\
             smithay = { path = \"../git/smithay\" }\n\
             drm-extras = { path = \"../git/smithay/drm-extras\" }\n"
        );
    }

    #[test]
    fn a_meson_option_the_project_doesnt_declare_is_refused_before_it_builds() {
        let styles = styles(&repository()).unwrap();
        let text = "[[package]]\nid = \"libsecret\"\nscope = \"runtime\"\n[package.meson]\n\
                    args = [\"-D gir=false\", \"-D b_lto=true\", \"--sysconfdir=/etc\"]\n";
        let mut package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        package.check_style(&styles).unwrap();
        // An older project keeps its options in meson_options.txt.
        let read = |path: &str| match path {
            "meson_options.txt" => Ok("option('introspection', type: 'boolean')\n\
                                       option('vapi',\n  type: 'boolean')\n"
                .to_owned()),
            _ => Err(format!("no {path}")),
        };
        let error = package
            .styled_by(&styles, &|| Ok(Vec::new()), &read)
            .unwrap_err();
        assert_eq!(
            error,
            "`libsecret`: the project has no option `gir`; it has `introspection`, `vapi`"
        );
    }

    #[test]
    fn the_build_system_styles_make_their_usual_three_steps() {
        let styles = styles(&repository()).unwrap();
        let script = |style: &str, args: &str| {
            let text = format!(
                "[[package]]\nid = \"x\"\nscope = \"runtime\"\n[package.{style}]\nargs = [{args}]\n"
            );
            let mut package = toml::from_str::<Recipes>(&text).unwrap().package.remove(0);
            package.check_style(&styles).unwrap();
            let top = || Ok(Vec::new());
            let read = |path: &str| match path {
                "meson.options" => Ok("option('docs', type: 'feature')\n".to_owned()),
                _ => Err(String::new()),
            };
            package.styled_by(&styles, &top, &read).unwrap().script
        };
        assert_eq!(
            script("meson", "\"-D docs=disabled\""),
            "meson setup /build/b . --prefix=$PREFIX --libdir=lib --buildtype=release \
             -D docs=disabled\nninja -C /build/b -j$NPROC\n\
             DESTDIR=$DEST ninja -C /build/b install\n"
        );
        assert_eq!(
            script("autotools", "\"--disable-nls\""),
            "./configure --prefix=$PREFIX --disable-nls\n\
             if grep -s 'WARNING: unrecognized options' config.log; then exit 1; fi\n\
             make -j$NPROC\nmake install DESTDIR=$DEST\n"
        );
        assert_eq!(
            script("cmake", ""),
            "cmake -S . -B /build/b -G Ninja -DCMAKE_INSTALL_PREFIX=$PREFIX \
             -DCMAKE_INSTALL_LIBDIR=lib -DCMAKE_BUILD_TYPE=Release\nninja -C /build/b -j$NPROC\n\
             DESTDIR=$DEST ninja -C /build/b install\n"
        );
    }

    #[test]
    fn compiler_flags_are_given_as_a_list_and_quoted_by_the_style() {
        let styles = styles(&repository()).unwrap();
        let script = |style: &str| {
            let text = format!(
                "[[package]]\nid = \"x\"\nscope = \"runtime\"\n[package.{style}]\n\
                 cflags = [\"-std=gnu17\", \"-include\", \"stdbool.h\"]\n\
                 cxxflags = [\"-I$WRATH_DEP_foo/include\", \"-DX=\\\"y\\\"\"]\n"
            );
            let mut package = toml::from_str::<Recipes>(&text).unwrap().package.remove(0);
            package.check_style(&styles).unwrap();
            let top = || Ok(Vec::new());
            let read = |_: &str| Err(String::new());
            package.styled_by(&styles, &top, &read).unwrap().script
        };
        let autotools = script("autotools");
        assert!(
            autotools.starts_with(
                "export CFLAGS=\"-O2 -std=gnu17 -include stdbool.h\"\n\
                 export CXXFLAGS=\"-O2 -I$WRATH_DEP_foo/include -DX=\\\"y\\\"\"\n./configure"
            ),
            "{autotools}"
        );
        for style in ["meson", "cmake"] {
            let text = script(style);
            assert!(
                text.starts_with("export CFLAGS=\"-std=gnu17 -include stdbool.h\"\n"),
                "{text}"
            );
        }
    }

    #[test]
    fn flags_set_both_as_a_list_and_in_env_are_refused() {
        let styles = styles(&repository()).unwrap();
        let text = "[[package]]\nid = \"x\"\nscope = \"runtime\"\n[package.autotools]\n\
                    cflags = [\"-std=gnu17\"]\nenv = { CFLAGS = \"-O2\" }\n";
        let mut package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        package.check_style(&styles).unwrap();
        let top = || Ok(Vec::new());
        let read = |_: &str| Err(String::new());
        let error = package.styled_by(&styles, &top, &read).unwrap_err();
        assert!(error.contains("say it once"), "{error}");
    }

    #[test]
    fn the_go_style_takes_the_files_the_go_sum_names_as_go_rs_did() {
        let styles = styles(&repository()).unwrap();
        let text = "[[package]]\nid = \"age\"\nscope = \"runtime\"\n[package.go]\n\
                    packages = [\"./cmd/age\"]\nldflags = \"-X main.Version=v1\"\n";
        let mut package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        package.check_style(&styles).unwrap();
        let go_sum = "filippo.io/edwards25519 v1.1.0 h1:FNf4=\n\
                      filippo.io/edwards25519 v1.1.0/go.mod h1:BxyF=\n\
                      github.com/BurntSushi/toml v1.2.0/go.mod h1:CxXY=\n";
        let package = package
            .styled_by(&styles, &|| Ok(vec!["go.sum".to_owned()]), &|_| {
                Ok(go_sum.to_owned())
            })
            .unwrap();
        let proxied = |path: &str| {
            (
                format!("https://proxy.golang.org/{path}"),
                Some(format!("goproxy/{path}")),
            )
        };
        let by_rust = vec![
            proxied("filippo.io/edwards25519/@v/v1.1.0.zip"),
            proxied("filippo.io/edwards25519/@v/v1.1.0.mod"),
            proxied("github.com/!burnt!sushi/toml/@v/v1.2.0.mod"),
        ];
        let by_style: Vec<(String, Option<String>)> = package
            .sources
            .iter()
            .map(|s| (s.url.clone(), s.into.clone()))
            .collect();
        assert_eq!(by_style, by_rust);
        assert!(package.sources.iter().all(|s| s.file));
        assert!(package.script.ends_with(
            "go build -trimpath -ldflags \"-X main.Version=v1\" -o $DEST$PREFIX/bin/ ./cmd/age\n"
        ));
    }

    fn repository() -> PathBuf {
        super::grapes_checkout()
    }

    #[test]
    fn the_cargo_style_makes_the_script_greetd_had_by_hand() {
        let styles = styles(&repository()).unwrap();
        let text = "[[package]]\nid = \"greetd\"\nversion = \"0.10.3\"\nscope = \"runtime\"\n\
                    [package.cargo]\nprograms = [\"greetd\", \"agreety\"]\n";
        let mut package = toml::from_str::<Recipes>(text).unwrap().package.remove(0);
        package.check_style(&styles).unwrap();
        let lock = "[[package]]\nname = \"greetd\"\nversion = \"0.10.3\"\n\n\
                    [[package]]\nname = \"itoa\"\nversion = \"1.0.15\"\n\
                    source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
                    checksum = \"abc\"\n";
        let package = package
            .styled_by(&styles, &|| Ok(vec!["Cargo.lock".to_owned()]), &|_| {
                Ok(lock.to_owned())
            })
            .unwrap();
        let golden = repository().join("styles/tests/cargo-greetd.sh");
        assert_eq!(package.script, fs::read_to_string(golden).unwrap());
        assert_eq!(package.sources.len(), 1);
        assert_eq!(
            package.sources[0].into.as_deref(),
            Some(".cargo-vendor/itoa-1.0.15")
        );
    }
}

#[cfg(test)]
mod styled_variant_tests {
    use super::*;

    const CARGO: &str = r#"
def build(recipe: Recipe, options: dict[str, typing.Any]) -> dict[str, typing.Any]:
    return {"script": "cargo build %s\n" % " ".join(options["features"])}

style(name = "cargo", locks = ["Cargo.lock"],
      options = {"features": option(types.list(types.str))}, build = build)
"#;

    fn styled(fields: &str) -> Package {
        let styles = vec![style::load("cargo.star", CARGO).unwrap()];
        let text = format!("[[package]]\nid = \"app\"\nscope = \"runtime\"\n{fields}");
        let mut package = recipe_from_str(&text);
        package.check_style(&styles).unwrap();
        let mut styled = restyle(package.clone()).unwrap();
        styled.unstyled = Some(Box::new(package));
        styled
    }

    fn restyle(package: Package) -> Result<Package, String> {
        let styles = vec![style::load("cargo.star", CARGO).unwrap()];
        let top = || Ok(vec!["Cargo.lock".to_owned()]);
        package.styled_by(&styles, &top, &|_| Ok(String::new()))
    }

    fn options(json: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_build_sets_a_style_option_and_the_style_makes_the_script_again() {
        let recipe = styled("[package.cargo]\nfeatures = [\"wayland\"]\n");
        assert_eq!(recipe.script, "cargo build wayland\n");
        let variant = recipe.variant("app-x11", &options(r#"{"features": ["x11"]}"#), &[]);
        let variant = restyle(variant.unwrap()).unwrap();
        assert_eq!(
            (variant.id.as_str(), variant.script.as_str()),
            ("app-x11", "cargo build x11\n")
        );
    }

    #[test]
    fn recipe_options_and_patches_come_before_the_style_script() {
        let recipe = styled(
            "[package.options.small]\ntype = \"bool\"\ndefault = false\ndoc = \"Smaller.\"\n",
        );
        let set = options(r#"{"small": true, "features": ["a"]}"#);
        let variant = restyle(
            recipe
                .variant("app-small", &set, &["--- a\n".to_owned()])
                .unwrap(),
        );
        let script = variant.unwrap().script;
        assert!(
            script.starts_with("export OPTION_small='true'\npatch -p1"),
            "{script}"
        );
        assert!(
            script.ends_with("WRATH_PATCH_0\ncargo build a\n"),
            "{script}"
        );
    }

    #[test]
    fn an_option_neither_the_recipe_nor_its_style_has_is_refused() {
        let recipe = styled("");
        let variant = recipe
            .variant("app-x", &options(r#"{"feature": ["a"]}"#), &[])
            .unwrap();
        let error = restyle(variant).unwrap_err();
        assert_eq!(
            error,
            "`app-x`: the cargo style has no option `feature`; it has `features`"
        );
    }
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    #[test]
    fn a_missing_program_module_or_header_is_found_at_the_end_of_a_log() {
        let cases = [
            (
                "src/meson.build:58:7: ERROR: Program 'cmake' not found or not executable",
                Missing::Program("cmake".into()),
            ),
            (
                "doc/meson.build:2:8: ERROR: Dependency \"scdoc\" not found, tried pkgconfig",
                Missing::Module("scdoc".into()),
            ),
            (
                "Looking for a fallback subproject for the dependency wayland-client",
                Missing::Module("wayland-client".into()),
            ),
            (
                "configure: error: no suitable Python interpreter found",
                Missing::Program("python3".into()),
            ),
            (
                "Number.h:17:10: fatal error: gmp.h: No such file or directory",
                Missing::Header("gmp.h".into()),
            ),
            (
                "/bin/sh: line 3: scdoc: command not found",
                Missing::Program("scdoc".into()),
            ),
            (
                "./configure: line 6130: PKG_PROG_PKG_CONFIG: command not found",
                Missing::Macro("PKG_PROG_PKG_CONFIG".into()),
            ),
            (
                "Installing src/wl-copy.fish to /usr/share/fish/vendor_completions.d",
                Missing::Outside("/usr/share/fish/vendor_completions.d".into()),
            ),
            (
                "install: cannot create regular file '/etc/udev/x.rules': Read-only file system",
                Missing::Outside("/etc/udev/x.rules".into()),
            ),
            (
                "OSError: [Errno 30] Read-only file system: '/wrath/store/abc-systemd/lib/x.service'",
                Missing::Outside("/wrath/store/abc-systemd/lib/x.service".into()),
            ),
        ];
        for (line, missing) in cases {
            let log = format!("checking things...\n{line}\nA full log can be found at x\n");
            assert_eq!(missing_in(&log), Some(missing), "{line}");
        }
        assert_eq!(missing_in("error: something else entirely\n"), None);
        assert_eq!(
            missing_in("Installing src/x to /wrath/store/abc-x/bin\nFAILED\n"),
            None
        );
    }

    #[test]
    fn the_hint_names_the_recipe_that_has_what_was_missing() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let mut built = Built::default();
        for (id, file) in [
            ("cmake", "bin/cmake"),
            ("gmp-lib", "include/gmp.h"),
            ("wayland", "lib/pkgconfig/wayland-client.pc"),
        ] {
            let path = StorePath::from_hash(&format!("{id}hash"));
            let at = lab.on_host(&path).join(file);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(at, "").unwrap();
            built.paths.insert(id.to_owned(), path);
        }
        let hint = |missing| failure_hint(&lab, &built, &missing);
        assert_eq!(
            hint(Missing::Program("cmake".into())),
            "`cmake` has the program `cmake`: add it to `deps`"
        );
        assert_eq!(
            hint(Missing::Header("gmp.h".into())),
            "`gmp-lib` has the header `gmp.h`: add it to `deps`, or to `propagates` of the \
             library whose headers include it"
        );
        assert_eq!(
            hint(Missing::Module("wayland-client".into())),
            "`wayland` has the pkg-config module `wayland-client`: add it to `deps`"
        );
        assert_eq!(
            hint(Missing::Program("scdoc".into())),
            "no recipe built so far has the program `scdoc`; one may need writing"
        );
        assert_eq!(
            hint(Missing::Outside("/usr/share/fish".into())),
            "it installs into `/usr/share/fish`, outside its prefix: set the option for that \
             directory to one under the prefix"
        );
    }
}

/// A checkout of grapes, whose recipes and styles tests read: `WRATH_GRAPES`, or one beside
/// wrath's.
#[cfg(test)]
fn grapes_checkout() -> PathBuf {
    std::env::var_os("WRATH_GRAPES").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../grapes"),
        PathBuf::from,
    )
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    const GHOSTTY: &str = "[[package]]\nid = \"ghostty\"\nscope = \"runtime\"\nscript = \"true\"\n\
                           files = [\"fix.patch\"]\n\n[[package]]\nid = \"ghostty-docs\"\n\
                           scope = \"runtime\"\nscript = \"true\"\n";

    /// A repository with a package's file, `jq/jq.toml`, and a family's, `gh/ghostty.toml`, with
    /// its own file `gh/ghostty/fix.patch`.
    fn repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let recipes = dir.path().join("recipes");
        fs::create_dir_all(recipes.join("gh/ghostty")).unwrap();
        fs::create_dir_all(recipes.join("jq")).unwrap();
        let jq = "[[package]]\nid = \"jq\"\nscope = \"runtime\"\nscript = \"true\"\n";
        fs::write(recipes.join("jq/jq.toml"), jq).unwrap();
        fs::write(recipes.join("gh/ghostty.toml"), GHOSTTY).unwrap();
        fs::write(recipes.join("gh/ghostty/fix.patch"), "a fix\n").unwrap();
        // A recipe's own files are never recipes, whatever they're called.
        fs::write(recipes.join("gh/ghostty/config.toml"), "x = 1\n").unwrap();
        dir
    }

    fn source(url: String) -> Source {
        Source {
            url,
            into: None,
            include: Vec::new(),
            sha256: None,
            integrity: None,
            file: false,
        }
    }

    #[test]
    fn recipe_files_are_the_files_of_packages_and_families() {
        let dir = repository();
        fs::write(dir.path().join("recipes/gh/ghostty.lock"), "").unwrap();
        assert_eq!(
            recipe_files(dir.path()).unwrap(),
            ["gh/ghostty.toml", "jq/jq.toml"]
        );
    }

    #[test]
    fn a_family_has_its_files_in_its_directory_and_its_pins_beside_it() {
        let dir = repository();
        let family = load(dir.path(), "gh/ghostty.toml").unwrap();
        assert_eq!(family[1].origin.dir, Path::new("recipes/gh/ghostty"));
        assert_eq!(
            family[1].origin.lock,
            Lock {
                file: "recipes/gh/ghostty.lock".into(),
                id: "ghostty-docs".into()
            }
        );
    }

    #[test]
    fn a_recipes_own_files_are_in_its_key_from_its_directory() {
        let dir = repository();
        let ghostty = load(dir.path(), "gh/ghostty.toml").unwrap().remove(0);
        let before = recipe_parts(dir.path(), &ghostty, &[]).unwrap();
        assert!(before.contains(&b"a fix\n".to_vec()));
        fs::write(dir.path().join("recipes/gh/ghostty/fix.patch"), "another\n").unwrap();
        assert_ne!(recipe_parts(dir.path(), &ghostty, &[]).unwrap(), before);
    }

    #[test]
    fn a_source_is_pinned_in_the_lock_beside_its_recipe_and_read_back_from_there() {
        let dir = repository();
        let file = dir.path().join("ghostty.tar.gz");
        fs::write(&file, "ghostty\n").unwrap();
        let url = format!("file://{}", file.display());
        let lab = Lab::new(dir.path().join("work"));
        let family = load(dir.path(), "gh/ghostty.toml").unwrap();
        let mut sources = Sources::load(dir.path()).unwrap();
        for package in &family {
            sources
                .fetch_source(&lab, &source(url.clone()), &package.origin.lock)
                .unwrap();
        }
        let hash = sha256_of(&file).unwrap();
        let lock = fs::read_to_string(dir.path().join("recipes/gh/ghostty.lock")).unwrap();
        let entry = format!("[[ghostty.sources]]\nurl = \"{url}\"\nhash = \"{hash}\"\n");
        assert!(lock.contains(&entry), "{lock}");
        assert!(lock.contains("[ghostty-docs]"), "{lock}");
        // Known from the lock, the source isn't fetched again.
        fs::remove_file(&file).unwrap();
        let mut again = Sources::load(dir.path()).unwrap();
        let lock = &family[0].origin.lock;
        assert_eq!(again.hash_of(&lab, &source(url), lock).unwrap(), hash);
    }

    #[test]
    fn with_locks_only_read_a_pin_in_another_recipes_lock_is_not_enough() {
        let dir = repository();
        let file = dir.path().join("ghostty.tar.gz");
        fs::write(&file, "ghostty\n").unwrap();
        let url = format!("file://{}", file.display());
        let lab = Lab::new(dir.path().join("work"));
        let family = load(dir.path(), "gh/ghostty.toml").unwrap();
        let (first, second) = (&family[0].origin.lock, &family[1].origin.lock);
        let mut sources = Sources::load(dir.path()).unwrap();
        sources
            .fetch_source(&lab, &source(url.clone()), first)
            .unwrap();
        let mut locked = Sources::load(dir.path()).unwrap();
        locked.locks = Locks::ReadOnly;
        let error = locked
            .hash_of(&lab, &source(url.clone()), second)
            .unwrap_err();
        assert!(error.contains("isn't pinned in"), "{error}");
        let error = locked
            .fetch_source(&lab, &source(url.clone()), second)
            .unwrap_err();
        assert!(error.contains("`--locked`"), "{error}");
        // The one whose lock pins it is fine.
        assert!(locked.hash_of(&lab, &source(url), first).is_ok());
    }

    #[test]
    fn a_url_pinned_two_ways_is_an_error_naming_both_locks() {
        let dir = repository();
        let pin = |hash: &str| {
            format!(
                "[x]\n\n[[x.sources]]\nurl = \"https://example.org/x.tar.gz\"\nhash = \"{hash}\"\n"
            )
        };
        fs::write(dir.path().join("recipes/gh/ghostty.lock"), pin("aa")).unwrap();
        fs::create_dir_all(dir.path().join("recipes/jq")).unwrap();
        fs::write(dir.path().join("recipes/jq/jq.toml"), "package = []\n").unwrap();
        fs::write(dir.path().join("recipes/jq/jq.lock"), pin("bb")).unwrap();
        let error = Sources::load(dir.path()).err().unwrap();
        assert!(error.contains("recipes/gh/ghostty.lock"), "{error}");
        assert!(error.contains("recipes/jq/jq.lock"), "{error}");
    }

    #[test]
    fn the_toolchain_is_what_its_roots_need() {
        let repository = grapes_checkout();
        let mut packages = Vec::new();
        for file in recipe_files(&repository).unwrap() {
            packages.extend(load(&repository, &file).unwrap());
        }
        let found: BTreeSet<String> = reached(packages, &TOOLCHAIN, Ok)
            .unwrap()
            .into_iter()
            .map(|package| package.id)
            .collect();
        for id in [
            "gcc-stage1",
            "binutils-stage1",
            "m4",
            "bison",
            "python",
            "glibc",
            "hello",
        ] {
            assert!(found.contains(id), "{found:?}");
        }
        assert!(!found.contains("bash"), "{found:?}");
    }
}

#[cfg(test)]
mod unfinished_tests {
    use super::*;

    #[test]
    fn what_a_build_cut_short_left_goes_unless_one_is_making_it_now() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let out = StorePath::from_hash("61b22f85d9efbd6d1ddec06ff66802c2a49a45e2-bison-3.8.2");
        let output = lab.on_host(&out);
        fs::create_dir_all(&output).unwrap();

        // With no build directory, it's a whole output, such as one fetched by its name.
        assert!(discard_unfinished(&lab, &out, true).unwrap());
        assert!(output.exists());

        let build_dir = build_dir_of(&lab, &out);
        fs::create_dir_all(&build_dir).unwrap();
        let building = build_lock(&lab, &out, "bison").unwrap();
        assert!(!discard_unfinished(&lab, &out, false).unwrap());
        assert!(output.exists() && build_dir.exists());

        // A program another test is just starting may still have the file too, so closing it isn't
        // enough.
        building.unlock().unwrap();
        assert!(discard_unfinished(&lab, &out, false).unwrap());
        assert!(!output.exists() && !build_dir.exists());

        fs::create_dir_all(&output).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        let _ours = build_lock(&lab, &out, "bison").unwrap();
        assert!(discard_unfinished(&lab, &out, true).unwrap());
        assert!(!output.exists() && !build_dir.exists());
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;

    const MESON: &str = r#"
def build(recipe: Recipe, options: dict[str, typing.Any]) -> dict[str, typing.Any]:
    return {"script": "meson setup\n", "deps": ["meson"]}

style(name = "meson", files = ["meson.build"], build = build)
"#;

    struct Set {
        dir: tempfile::TempDir,
        lab: Lab,
        tarball: PathBuf,
    }

    /// A set with one recipe, `app`, built by the meson style from a downloaded source.
    fn set() -> Set {
        let dir = tempfile::tempdir().unwrap();
        let tarball = dir.path().join("app-1.0.tar.gz");
        fs::write(&tarball, "app\n").unwrap();
        let recipe = format!(
            "[[package]]\nid = \"app\"\nversion = \"1.0\"\nscope = \"runtime\"\n\
             sources = [{{ url = \"file://{}\" }}]\n\n[package.meson]\n",
            tarball.display()
        );
        fs::create_dir_all(dir.path().join("recipes/ap")).unwrap();
        fs::write(dir.path().join("recipes/ap/app.toml"), recipe).unwrap();
        fs::create_dir_all(dir.path().join("styles")).unwrap();
        fs::write(dir.path().join("styles/meson.star"), MESON).unwrap();
        let lab = Lab::new(dir.path().join("work"));
        Set { dir, lab, tarball }
    }

    impl Set {
        fn styled(&self, code: &str, locks: Locks) -> Result<Package, String> {
            let styles = [style::load("meson.star", code).unwrap()];
            let mut sources = Sources::load(self.dir.path()).unwrap();
            sources.locks = locks;
            let package = load(self.dir.path(), "ap/app.toml").unwrap().remove(0);
            style_one(&self.lab, self.dir.path(), &styles, &mut sources, package)
        }

        fn lock(&self) -> BTreeMap<String, PackageLock> {
            read_lock(&self.dir.path().join("recipes/ap/app.lock")).unwrap()
        }

        fn key(&self, package: &Package) -> Vec<Vec<u8>> {
            let mut sources = Sources::load(self.dir.path()).unwrap();
            let hashes: Vec<String> = package
                .sources
                .iter()
                .map(|source| {
                    sources
                        .hash_of(&self.lab, source, &package.origin.lock)
                        .unwrap()
                })
                .collect();
            let hashes: Vec<&str> = hashes.iter().map(String::as_str).collect();
            recipe_parts(self.dir.path(), package, &hashes).unwrap()
        }

        /// Takes the source away, downloaded and kept, so only the lock can say what it holds.
        fn lose_source(&self) {
            fs::remove_file(&self.tarball).unwrap();
            fs::remove_dir_all(self.lab.work.join("sources")).unwrap();
        }
    }

    #[test]
    fn styling_records_what_the_style_made_in_the_lock() {
        let set = set();
        let styled = set.styled(MESON, Locks::Written).unwrap();
        assert!(!styled.planned);
        assert!(styled.script.ends_with("meson setup\n"));
        let made = set.lock()["app"].made().unwrap();
        assert_eq!(made.style, "meson");
        assert_eq!(made.deps, ["meson"]);
        assert_eq!(Some(made.record), styled.record);
    }

    #[test]
    fn a_recorded_recipe_is_planned_without_its_source_with_the_same_key() {
        let set = set();
        let styled = set.styled(MESON, Locks::Written).unwrap();
        let key = set.key(&styled);
        set.lose_source();
        let planned = set.styled(MESON, Locks::Written).unwrap();
        assert!(planned.planned);
        assert!(planned.dep_ids().unwrap().contains(&"meson".to_owned()));
        assert_eq!(set.key(&planned), key);
    }

    #[test]
    fn a_style_changed_to_make_the_same_script_is_styled_again_and_keeps_the_key() {
        let set = set();
        let before = set.styled(MESON, Locks::Written).unwrap();
        let from = set.lock()["app"].from.clone();
        let changed = format!("{MESON}\n# Reworded.\n");
        let after = set.styled(&changed, Locks::Written).unwrap();
        assert!(!after.planned);
        assert_ne!(set.lock()["app"].from, from);
        assert_eq!(set.key(&after), set.key(&before));
    }

    #[test]
    fn a_style_that_makes_something_else_changes_the_record_and_the_key() {
        let set = set();
        let before = set.styled(MESON, Locks::Written).unwrap();
        let after = set.styled(
            &MESON.replace("meson setup", "meson setup -D x=1"),
            Locks::Written,
        );
        let after = after.unwrap();
        assert_ne!(after.record, before.record);
        assert_ne!(set.key(&after), set.key(&before));
    }

    #[test]
    fn a_pinned_set_whose_lock_is_behind_its_styles_is_refused_and_left_as_it_was() {
        let set = set();
        set.styled(MESON, Locks::Written).unwrap();
        let lock = fs::read_to_string(set.dir.path().join("recipes/ap/app.lock")).unwrap();
        let error = set
            .styled(&format!("{MESON}\n# Reworded.\n"), Locks::ReadOnly)
            .unwrap_err();
        assert!(error.contains("doesn't record"), "{error}");
        let after = fs::read_to_string(set.dir.path().join("recipes/ap/app.lock")).unwrap();
        assert_eq!(after, lock);
    }

    #[test]
    fn a_recipe_that_lists_what_its_style_adds_is_styled_again() {
        let set = set();
        set.styled(MESON, Locks::Written).unwrap();
        let file = set.dir.path().join("recipes/ap/app.toml");
        let recipe = fs::read_to_string(&file).unwrap();
        let listed = recipe.replace(
            "scope = \"runtime\"\n",
            "scope = \"runtime\"\ndeps = [\"meson\"]\n",
        );
        fs::write(&file, listed).unwrap();
        let again = set.styled(MESON, Locks::Written).unwrap();
        assert!(!again.planned);
        assert_eq!(set.lock()["app"].made().unwrap().deps, Vec::<String>::new());
    }

    #[test]
    fn a_pinned_set_never_pins_a_source() {
        let set = set();
        let error = set.styled(MESON, Locks::ReadOnly).unwrap_err();
        assert!(error.contains("isn't pinned"), "{error}");
        assert!(!set.dir.path().join("recipes/ap/app.lock").exists());
    }

    #[test]
    fn a_plan_fetches_and_pins_nothing_and_says_what_brings_the_lock_up_to_date() {
        let set = set();
        let error = set.styled(MESON, Locks::Planned).unwrap_err();
        assert!(error.contains("isn't pinned"), "{error}");
        assert!(error.contains("a plan only reads locks"), "{error}");
        assert!(!set.dir.path().join("recipes/ap/app.lock").exists());
        assert!(!set.lab.work.join("sources").exists());
    }
}

#[cfg(test)]
mod tree_record_tests {
    use super::*;

    #[test]
    fn a_recipe_built_from_a_tree_of_a_checkout_is_always_styled_and_never_recorded() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("project")).unwrap();
        fs::write(dir.path().join("project/meson.build"), "project('p')\n").unwrap();
        fs::create_dir_all(dir.path().join("recipes/pr")).unwrap();
        let recipe = "[[package]]\nid = \"project\"\nscope = \"runtime\"\n\
                      sources = [{ url = \"tree:project\", include = [\"meson.build\"] }]\n\n\
                      [package.meson]\n";
        fs::write(dir.path().join("recipes/pr/project.toml"), recipe).unwrap();
        let meson = "def build(recipe: Recipe, options: dict[str, typing.Any]) -> \
                     dict[str, typing.Any]:\n    return {\"script\": \"meson setup\\n\"}\n\n\
                     style(name = \"meson\", files = [\"meson.build\"], build = build)\n";
        fs::create_dir_all(dir.path().join("styles")).unwrap();
        fs::write(dir.path().join("styles/meson.star"), meson).unwrap();
        let styles = [style::load("meson.star", meson).unwrap()];
        let lab = Lab::new(dir.path().join("work"));
        for _ in 0..2 {
            let mut sources = Sources::load(dir.path()).unwrap();
            sources.locks = Locks::ReadOnly;
            let package = load(dir.path(), "pr/project.toml").unwrap().remove(0);
            let styled = style_one(&lab, dir.path(), &styles, &mut sources, package).unwrap();
            assert!(!styled.planned);
            assert!(!styled.restyled_now());
        }
        assert!(!dir.path().join("recipes/pr/project.lock").exists());
    }
}

#[cfg(test)]
mod search_path_tests {
    use super::*;

    fn python() -> SearchPath {
        SearchPath {
            variable: "PYTHONPATH".into(),
            files: vec!["site".into()],
            separator: colon(),
        }
    }

    fn path(name: &str) -> StorePath {
        StorePath::derive(name, &[name.as_bytes()])
    }

    /// `jinja` and `markupsafe` have `site`; `zlib` doesn't.
    fn values(declaring: &[&str]) -> BTreeMap<String, String> {
        let deps = [
            ("python3", vec![path("python3")]),
            ("jinja", vec![path("jinja")]),
            ("zlib", vec![path("zlib")]),
            (
                "markupsafe",
                vec![path("markupsafe-bin"), path("markupsafe")],
            ),
        ];
        let with_site = [path("jinja"), path("markupsafe")];
        search_path_values(
            &deps,
            |id| {
                if declaring.contains(&id) {
                    vec![python()]
                } else {
                    Vec::new()
                }
            },
            |output, file| file == "site" && with_site.contains(output),
        )
    }

    #[test]
    fn a_build_with_the_declaring_package_lists_its_dependencies_directories_in_order() {
        let found = values(&["python3"]);
        let expected = format!(
            "{}/site:{}/site",
            path("jinja").inside(),
            path("markupsafe").inside()
        );
        assert_eq!(found, BTreeMap::from([("PYTHONPATH".into(), expected)]));
    }

    #[test]
    fn without_the_declaring_package_there_is_no_variable() {
        assert!(values(&[]).is_empty());
    }

    #[test]
    fn two_packages_declaring_one_variable_list_each_directory_once() {
        assert_eq!(values(&["python3", "jinja"]), values(&["python3"]));
    }

    #[test]
    fn a_variable_nothing_lists_is_left_out() {
        let deps = [("python3", vec![path("python3")])];
        let found = search_path_values(&deps, |_| vec![python()], |_, _| false);
        assert!(found.is_empty());
    }
}

#[cfg(test)]
mod raw_output_tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn what_a_build_made_is_put_back_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let out = StorePath::derive("build", &[b"demo"]).named("demo-1.0");
        let root = lab.on_host(&out);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/demo"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(root.join("bin/demo"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("README"), "demo\n").unwrap();
        symlink("demo", root.join("bin/again")).unwrap();

        keep_raw_output(&lab, &out).unwrap();
        assert!(raw_output(&lab, &out).is_file());
        remove(&root).unwrap();
        put_back_raw_output(&lab, &out).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("bin/demo")).unwrap(),
            "#!/bin/sh\n"
        );
        let mode = fs::metadata(root.join("bin/demo"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(
            fs::read_link(root.join("bin/again")).unwrap(),
            Path::new("demo")
        );
        assert_eq!(fs::read_to_string(root.join("README")).unwrap(), "demo\n");
    }

    #[test]
    fn a_fix_up_is_recorded_by_its_build_and_rules() {
        let lab = Lab::new("/nonexistent/work");
        let out = StorePath::derive("build", &[b"demo"]);
        let record = crate::fixup::fixed_record(&lab, &out, true);
        let name = record.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(out.hash()), "{name}");
        assert!(name.ends_with(&crate::fixup::rules()[..16]), "{name}");
        assert_eq!(crate::fixup::rules().len(), 64);
        // A package that stays where it was built is never fixed up again by other rules.
        let stays = crate::fixup::fixed_record(&lab, &out, false);
        assert!(
            stays.to_string_lossy().ends_with("-built"),
            "{}",
            stays.display()
        );
    }

    #[test]
    fn what_a_build_made_goes_once_nothing_fixed_up_from_it_is_in_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let (kept, gone) = (
            StorePath::derive("build", &[b"kept"]).named("kept-1.0"),
            StorePath::derive("build", &[b"gone"]).named("gone-1.0"),
        );
        let output = StorePath::derive("out", &[b"kept"]);
        fs::create_dir_all(lab.on_host(&output)).unwrap();
        for (out, record) in [
            (&kept, format!("out={}", output.hash())),
            (
                &gone,
                "out=0000000000000000000000000000000000000000".to_owned(),
            ),
        ] {
            for file in [
                raw_output(&lab, out),
                lab.work.join("done").join(out.hash()),
                crate::fixup::fixed_record(&lab, out, true),
            ] {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(
                    &file,
                    if file.starts_with(lab.work.join("fixed")) {
                        record.clone()
                    } else {
                        String::new()
                    },
                )
                .unwrap();
            }
        }

        // A build whose fix-up never finished left what it made and no record.
        let orphan = StorePath::derive("build", &[b"orphan"]).named("orphan-1.0");
        fs::write(raw_output(&lab, &orphan), "").unwrap();

        assert_eq!(forget_raw_outputs(&lab, false).unwrap(), 2);
        assert!(!raw_output(&lab, &orphan).exists());
        assert!(raw_output(&lab, &kept).exists());
        assert!(crate::fixup::fixed_record(&lab, &kept, true).exists());
        assert!(!raw_output(&lab, &gone).exists());
        assert!(!crate::fixup::fixed_record(&lab, &gone, true).exists());
        assert!(!lab.work.join("done").join(gone.hash()).exists());

        // All of them, though what's in the store stays fixed up and built.
        assert_eq!(forget_raw_outputs(&lab, true).unwrap(), 1);
        assert!(!raw_output(&lab, &kept).exists());
        assert!(crate::fixup::fixed_record(&lab, &kept, true).exists());
    }

    #[test]
    fn the_records_of_what_a_system_was_built_with_stay_as_long_as_the_system() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let system = StorePath::derive("system", &[b"one"]).named("system");
        fs::create_dir_all(lab.on_host(&system)).unwrap();
        // A compiler, which no machine has in its store.
        let tool = StorePath::derive("build", &[b"tool"]).named("gcc-15");
        let record = crate::fixup::fixed_record(&lab, &tool, true);
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, "out=0000000000000000000000000000000000000000").unwrap();
        let key = [(tool.hash(), Vec::new())];
        crate::records::keep(&lab, &system, key, &Default::default()).unwrap();

        forget_raw_outputs(&lab, false).unwrap();
        assert!(record.exists());

        fs::remove_dir(lab.on_host(&system)).unwrap();
        forget_raw_outputs(&lab, false).unwrap();
        assert!(!record.exists());
    }
}

#[cfg(test)]
mod readable_tests {
    use super::*;

    const OUT: &str = "2222222222222222222222222222222222222222-jq-1.8";
    const DEV: &str = "3333333333333333333333333333333333333333-jq-1.8-dev";

    #[test]
    fn what_was_built_is_readable_only_with_every_output_known() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let (out, dev) = (StorePath::from_hash(OUT), StorePath::from_hash(DEV));
        fs::create_dir_all(lab.on_host(&out)).unwrap();
        let mut built = Built::default();
        built.paths.insert("jq".into(), out.clone());
        assert!(readable(&lab, &built, "jq"));
        built.outputs.insert(
            "jq".into(),
            split::Outputs::from([(split::Class::Out, out), (split::Class::Dev, dev.clone())]),
        );
        // An image has what runs, and not its headers and `.pc` files.
        assert!(!readable(&lab, &built, "jq"));
        // Their listing, kept beside the store as a system's build keeps it, is enough.
        fs::create_dir_all(lab.on_host(&dev).join("lib/pkgconfig")).unwrap();
        assert!(crate::cache::keep_listing(&lab, &dev).unwrap());
        fs::remove_dir_all(lab.on_host(&dev)).unwrap();
        assert!(readable(&lab, &built, "jq"));
        assert!(crate::cache::has_dir(&lab, &dev, "lib/pkgconfig").unwrap());
        assert!(!crate::cache::has_dir(&lab, &dev, "include").unwrap());
        fs::remove_file(crate::cache::kept_listing(&lab, &dev)).unwrap();
        assert!(!readable(&lab, &built, "jq"));
    }
}

#[cfg(test)]
mod description_tests {
    use super::*;

    #[test]
    fn a_build_runs_what_its_key_has_and_only_the_jobs_besides() {
        let env = BTreeMap::from([("OUT".to_owned(), "/wrath/store/x".to_owned())]);
        let description = Description { env: env.clone() };
        let part = String::from_utf8(description.part()).unwrap();
        assert!(part.contains(sandbox::fixed()), "{part}");
        assert!(part.contains(&format!("{env:?}")), "{part}");
        assert!(
            part.contains(&format!("{:?}", wrapped("$WRATH_SCRIPT"))),
            "{part}"
        );

        let mut run = description.env();
        assert!(run.remove("NPROC").is_some());
        assert_eq!(run, env);
        assert_eq!(description.argv("make")[2], wrapped("make"));
    }
}

#[cfg(test)]
mod described_tests {
    use super::*;

    fn dep(id: &str) -> Dep {
        Dep {
            id: id.to_owned(),
            view: true,
            rpath: true,
            skip: Vec::new(),
            propagate: Propagate::All,
            exclude: Vec::new(),
        }
    }

    #[test]
    fn what_a_key_was_worked_out_from_tells_each_part_apart() {
        let mut built = Built::default();
        let zlib = StorePath::from_hash("1111111111111111111111111111111111111111-zlib");
        built.paths.insert("zlib".into(), zlib.clone());
        let env = BTreeMap::from([("OUT".to_owned(), "/wrath/store/x".to_owned())]);
        let description = Description { env };
        let recipe = vec![b"make".to_vec()];
        let deps = [dep("zlib")];
        let described = description.described(&recipe, &deps, &built, None);
        assert_eq!(described["deps"]["zlib"], zlib.hash());
        assert_eq!(described["sandbox"], sandbox::fixed());
        assert!(described["settled"].is_null());
        assert_eq!(described["env"]["OUT"].as_str().unwrap().len(), 16);

        let other = description.described(&[b"make install".to_vec()], &deps, &built, None);
        assert_ne!(other["recipe"], described["recipe"]);
        assert_eq!(other["env"], described["env"]);
        // Parts are told apart by their lengths, so moving bytes between them changes it.
        let split = description.described(&[b"ma".to_vec(), b"ke".to_vec()], &deps, &built, None);
        assert_ne!(split["recipe"], described["recipe"]);
        let settled = description.described(&recipe, &deps, &built, Some("rules"));
        assert_eq!(settled["settled"], "rules");
    }
}
