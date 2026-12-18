//! Where wrath finds grapes, the set it builds from (its recipes, styles, pins and modules), and
//! where it builds: the store and its records, which are the tool's (0036).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use wrath_model::{Lock, Model, Source};

pub use wrath_starlark::HOST_API;

/// The file a set says what it is in.
const SET_FILE: &str = "set.toml";

/// The variable naming a checkout of grapes to build from when the command gives none.
pub const GRAPES_VARIABLE: &str = "WRATH_GRAPES";

/// Where a configuration's grapes comes from when it declares no `[sources.grapes]`. Its lock
/// pins it the first time a command reads it, as it does any source.
pub const GRAPES_URL: &str = wrath_eval::GRAPES_URL;

/// The name grapes has among a configuration's sources and in its lock.
pub const GRAPES_SOURCE: &str = "grapes";

/// The system running on this machine, with the grapes it was built from at [`GRAPES_LINK`] and
/// its model at [`RUNNING_MODEL`].
const RUNNING_SYSTEM: &str = "/run/system";
const GRAPES_LINK: &str = "grapes";
const RUNNING_MODEL: &str = "etc/wrath/model.json";

struct Places {
    given: Option<PathBuf>,
    config: Option<PathBuf>,
    /// Decided the first time a command needs grapes, so commands that don't, such as a
    /// rollback, never fetch it.
    grapes: OnceLock<Result<PathBuf, String>>,
    work: PathBuf,
}

static PLACES: OnceLock<Places> = OnceLock::new();

/// Says, once per command, where grapes and the work are for wrath at `root`: `grapes` given on
/// the command line as `--source grapes=DIR`, or in `WRATH_GRAPES`, or else the one the
/// configuration at `config` builds on.
pub fn init(root: &Path, grapes: Option<PathBuf>, config: Option<&Path>, named: bool) {
    let cwd = std::env::current_dir().unwrap_or_default();
    let places = Places {
        given: grapes.or_else(|| std::env::var_os(GRAPES_VARIABLE).map(PathBuf::from)),
        config: building_for(config, named, &cwd),
        grapes: OnceLock::new(),
        work: machine_work(root).unwrap_or_else(|| root.join("build/work")),
    };
    // Tests may decide more than once; the first decision stands.
    let _ = PLACES.set(places);
}

/// Where the builder works for wrath at `root` when it builds into the machine's store (see
/// [`uses_machine_store`]): [`MACHINE_WORK`], whose `store` is the machine's store, so what's
/// fetched or built lands where the system runs it. `None` for a checkout.
fn machine_work(root: &Path) -> Option<PathBuf> {
    if !uses_machine_store(root, Path::new(wrath_build::store::STORE_DIR).is_dir()) {
        return None;
    }
    let work = PathBuf::from(MACHINE_WORK);
    let store = work.join("store");
    // Made by whoever can, which is root; a command that only reads needs neither.
    if fs::symlink_metadata(&store).is_err() && fs::create_dir_all(&work).is_ok() {
        // Only root writes the records machines trust what they fetch by, whatever its umask.
        let _ = fs::set_permissions(&work, std::os::unix::fs::PermissionsExt::from_mode(0o755));
        let _ = std::os::unix::fs::symlink(wrath_build::store::STORE_DIR, &store);
    }
    Some(work)
}

/// Whether wrath at `root` builds into the machine's store: the copy installed in it does, and on
/// a machine with a store, so does a copy of wrath's package kept elsewhere, such as one copied
/// in to upgrade by hand. A checkout keeps a store of its own.
fn uses_machine_store(root: &Path, machine_has_store: bool) -> bool {
    root.starts_with(wrath_build::store::STORE_DIR)
        || (machine_has_store && root.ends_with("share/wrath"))
}

/// Where the builder keeps its records on a machine, beside the store.
const MACHINE_WORK: &str = "/wrath/work";

/// `path` as the machine's store has it, for one the builder made through [`MACHINE_WORK`]'s link,
/// so generations name the store and not the link to it.
pub fn in_store(path: &Path) -> PathBuf {
    match path.strip_prefix(Path::new(MACHINE_WORK).join("store")) {
        Ok(rest) => Path::new(wrath_build::store::STORE_DIR).join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// The configuration whose grapes a command builds from: `config`, unless the command runs in a
/// checkout of grapes and wasn't told a configuration (`named`), as when working on grapes on a
/// machine whose own configuration is found anyway.
fn building_for(config: Option<&Path>, named: bool, cwd: &Path) -> Option<PathBuf> {
    config
        .filter(|_| named || here(cwd).is_err())
        .map(Path::to_path_buf)
}

/// Where grapes is, the set this command builds from.
pub fn grapes() -> Result<PathBuf, String> {
    let places = PLACES
        .get()
        .ok_or_else(|| "where grapes is hasn't been decided".to_owned())?;
    places
        .grapes
        .get_or_init(|| resolve(places.given.as_deref(), places.config.as_deref()))
        .clone()
}

/// Whether this command builds from a directory given for it, in place of the pinned grapes.
pub fn given() -> bool {
    PLACES.get().is_some_and(|places| places.given.is_some())
}

/// Where this command builds: the store and the builder's records.
pub fn work() -> PathBuf {
    PLACES
        .get()
        .map_or_else(|| PathBuf::from("build/work"), |places| places.work.clone())
}

/// Where grapes comes from for one command.
#[derive(Debug, PartialEq, Eq)]
enum Origin {
    /// A directory given for this command.
    Given(PathBuf),
    /// The configuration's grapes, followed at this URL, at the version its lock pins.
    Configured(String),
    /// The checkout of grapes the command runs in, when there's no configuration.
    Here,
}

fn origin(given: Option<&Path>, config: Option<&Path>) -> Origin {
    match (given, config) {
        (Some(dir), _) => Origin::Given(dir.to_path_buf()),
        (None, Some(config)) => Origin::Configured(grapes_url(config)),
        (None, None) => Origin::Here,
    }
}

/// Where wrath lives when a lock pins it and says nowhere else.
pub const WRATH_URL: &str = "github:wrath-os/wrath";

/// The tree of wrath a system's wrath is built from: `given`, from `--source wrath=DIR`; else the
/// version the lock of the configuration at `config` pins, so a machine upgrades wrath like any
/// other package when the lock moves it; else the running wrath's own tree, `running`, which is
/// a checkout or the tree a packaged wrath carries.
pub fn wrath_tree(
    given: Option<&Path>,
    config: Option<&Path>,
    running: &Path,
) -> Result<PathBuf, String> {
    if let Some(dir) = given {
        return Ok(dir.to_path_buf());
    }
    match config.and_then(pinned_wrath) {
        // The running wrath, from the running system, was built from the pinned version.
        Some(pin)
            if running.starts_with(wrath_build::store::STORE_DIR)
                && built_with(Path::new(RUNNING_SYSTEM), &pin) =>
        {
            Ok(running.to_path_buf())
        }
        Some(pin) => crate::trees::fetch(&pin).map_err(|e| {
            format!(
                "cannot fetch the wrath the lock pins from {}: {e}; to build wrath from a \
                 checkout, give `--source wrath=DIR`",
                pin.url
            )
        }),
        None => Ok(running.to_path_buf()),
    }
}

/// The version of wrath the lock of the configuration at `config` pins, once it's locked.
fn pinned_wrath(config: &Path) -> Option<Source> {
    crate::read_lock(config)
        .ok()
        .flatten()?
        .sources
        .get(wrath_model::WRATH_SOURCE)
        .cloned()
        .filter(|pin| pin.is_locked() && !pin.url.is_empty())
}

/// The version of wrath the lock of the configuration at `config` pins, when an installed wrath,
/// whose own tree `running` is in the store, isn't it: the running system wasn't built with it.
/// A checkout of wrath is never replaced, since it's what's being worked on.
pub fn pinned_instead(config: &Path, running: &Path) -> Option<Source> {
    pinned_instead_on(config, running, Path::new(RUNNING_SYSTEM))
}

/// [`pinned_instead`] on a machine whose running system is at `system`.
fn pinned_instead_on(config: &Path, running: &Path, system: &Path) -> Option<Source> {
    if !running.starts_with(wrath_build::store::STORE_DIR) {
        return None;
    }
    pinned_wrath(config).filter(|pin| !built_with(system, pin))
}

/// Whether the system at `system` was built with wrath at `pin`, as its model records.
fn built_with(system: &Path, pin: &Source) -> bool {
    crate::read_model(&system.join(RUNNING_MODEL)).is_ok_and(|model| {
        model
            .sources
            .get(wrath_model::WRATH_SOURCE)
            .is_some_and(|built| built.url == pin.url && built.hash == pin.hash)
    })
}

/// The URL the configuration at `config` follows grapes at: the one it declares, or grapes' own.
pub fn grapes_url(config: &Path) -> String {
    wrath_eval::declared_source(&wrath_eval::DirFs::new(config), None, GRAPES_SOURCE)
        .unwrap_or_else(|| GRAPES_URL.to_owned())
}

fn resolve(given: Option<&Path>, config: Option<&Path>) -> Result<PathBuf, String> {
    let dir = match origin(given, config) {
        Origin::Given(dir) => {
            if let Some(pin) = config.and_then(grapes_pin) {
                crate::style::note(&format!(
                    "grapes from {}, not {pin}, the version the lock pins",
                    dir.display()
                ));
            }
            given_dir(dir)?
        }
        Origin::Configured(url) => {
            // A pinned version is used as it is: what its locks lack is an error, never written.
            wrath_build::chain::read_only_locks();
            fetched(config.expect("a configured grapes has a config"), &url)?
        }
        Origin::Here => here(&std::env::current_dir().unwrap_or_default())?,
    };
    check(&dir)?;
    wrath_build::seed::set_pin(dir.join("seed.pin"));
    Ok(dir)
}

/// The version of grapes the lock of the configuration at `config` pins, as
/// `d204e8e85e0c (2026-12-03)`, which a given directory builds in place of.
fn grapes_pin(config: &Path) -> Option<String> {
    let lock = crate::read_lock(config).ok()??;
    lock.sources.get(GRAPES_SOURCE).map(shown_pin)
}

fn shown_pin(pin: &Source) -> String {
    let rev = pin
        .rev
        .as_deref()
        .map_or("an unnamed version", |rev| &rev[..rev.len().min(12)]);
    match &pin.date {
        Some(date) => format!("{rev} ({date})"),
        None => rev.to_owned(),
    }
}

/// What to say after the configuration at `config` names an option grapes doesn't have, when
/// grapes is the version its lock pins: the option may be newer than that version.
pub fn unknown_option_note(config: &Path) -> Option<String> {
    if given() {
        return None;
    }
    let pin = grapes_pin(config)?;
    Some(format!(
        "the lock pins grapes at {pin}; if the option is newer, `wrath update` moves grapes to it"
    ))
}

/// Keeps grapes' pin in `sources`, a lock being written from what the configuration names. One
/// that doesn't declare grapes still builds on it, so its pin is the one this command read, or
/// else the one the lock had, `previous`, as wrath's own is kept.
pub fn keep_pin(sources: &mut BTreeMap<String, Source>, previous: Option<&Lock>) {
    let read = crate::fetch::fetched().remove(GRAPES_SOURCE);
    let had = previous.and_then(|lock| lock.sources.get(GRAPES_SOURCE).cloned());
    if let Some(pin) = read.or(had) {
        sources.entry(GRAPES_SOURCE.to_owned()).or_insert(pin);
    }
}

/// Grapes' newest pin when `wrath update` moves grapes (`moving`) while the command builds from
/// a directory given for it, which it doesn't fetch: the lock still follows grapes at `url`,
/// where the configuration has it, as `follow` finds its newest commit. Otherwise `None`, and
/// the pin is whatever this command read.
pub fn newest_while_given(
    given: bool,
    moving: bool,
    url: &str,
    follow: impl FnOnce(&str) -> Result<Source, String>,
) -> Result<Option<Source>, String> {
    if !(given && moving) {
        return Ok(None);
    }
    follow(url)
        .map(Some)
        .map_err(|message| format!("source `{GRAPES_SOURCE}`: {message}"))
}

/// Grapes at `url` for the configuration at `config`, at the version its lock pins, or its
/// newest when this command may fetch it, as includes are.
fn fetched(config: &Path, url: &str) -> Result<PathBuf, String> {
    let running = Path::new(RUNNING_SYSTEM);
    let pinned = !crate::fetch::follows_newest(GRAPES_SOURCE);
    if let Some((dir, pin)) = running_copy(config, url, running).filter(|_| pinned) {
        crate::fetch::note(GRAPES_SOURCE, pin);
        return Ok(dir);
    }
    let tree =
        wrath_eval::ConfigFs::source(&crate::fetch::Sourced::dir(config), GRAPES_SOURCE, url)
            .map_err(|e| {
                let mut message = format!("cannot fetch grapes from {url}: {e}");
                if pinned && whole_set(&running.join(GRAPES_LINK)) {
                    message.push_str(&format!(
                        "; to use the grapes the running system was built with instead, give \
                         `--source grapes={}`",
                        running.join(GRAPES_LINK).display()
                    ));
                } else {
                    message
                        .push_str("; to build from a checkout, give it with `--source grapes=DIR`");
                }
                message
            })?;
    tree.dir()
        .map(Path::to_path_buf)
        .ok_or_else(|| "grapes isn't on disk".to_owned())
}

/// The grapes the system at `running` carries, when it's the version the lock next to `config`
/// pins for `url`: the one it was built with, as its model records, so nothing needs fetching.
/// Any other version is never used in its place.
fn running_copy(config: &Path, url: &str, running: &Path) -> Option<(PathBuf, Source)> {
    let lock = crate::read_lock(config).ok()??;
    let pin = lock.sources.get(GRAPES_SOURCE)?;
    let model = crate::read_model(&running.join(RUNNING_MODEL)).ok()?;
    let built_with = model.sources.get(GRAPES_SOURCE)?;
    let dir = running.join(GRAPES_LINK);
    let same = pin.url == url && pin.is_locked() && built_with.url == pin.url;
    (same && built_with.hash == pin.hash && whole_set(&dir)).then(|| (dir, pin.clone()))
}

/// The grapes the running system was built with, which it carries, when it carries all of it.
pub fn carried_grapes() -> Option<PathBuf> {
    let dir = Path::new(RUNNING_SYSTEM).join(GRAPES_LINK);
    whole_set(&dir).then_some(dir)
}

/// Whether `dir` has everything of a set a command can build with: a copy missing part of it
/// would fail later with errors about what's missing rather than about grapes.
fn whole_set(dir: &Path) -> bool {
    [SET_FILE, "seed.pin"]
        .iter()
        .all(|file| dir.join(file).is_file())
        && ["recipes", "styles", "modules"]
            .iter()
            .all(|sub| dir.join(sub).is_dir())
}

/// The sources the running system was built from, as its model records them, on a machine that
/// runs a wrath system.
pub fn running_sources() -> Option<std::collections::BTreeMap<String, Source>> {
    let model = crate::read_model(&Path::new(RUNNING_SYSTEM).join(RUNNING_MODEL)).ok()?;
    Some(model.sources)
}

/// The configuration the running system was built from, as it carries it, when it does and
/// whoever runs this may read it: only root may.
pub fn running_configuration() -> Option<PathBuf> {
    carried_configuration(&Path::new(RUNNING_SYSTEM).join(wrath_build::graph::CONFIGURATION))
}

fn carried_configuration(dir: &Path) -> Option<PathBuf> {
    let readable = |path: &Path| fs::read(path).is_ok();
    let mut roles = fs::read_dir(dir.join("roles"))
        .into_iter()
        .flatten()
        .flatten();
    (readable(&dir.join("system.toml")) || roles.any(|role| readable(&role.path())))
        .then(|| dir.to_owned())
}

/// The running system's model and the grapes it was built with, when it carries the whole set:
/// what a following machine runs packages from, with no configuration on its disk to read.
pub fn running_system() -> Option<(Model, PathBuf)> {
    let running = Path::new(RUNNING_SYSTEM);
    let grapes = running.join(GRAPES_LINK);
    if !whole_set(&grapes) {
        return None;
    }
    let model = crate::read_model(&running.join(RUNNING_MODEL)).ok()?;
    Some((model, grapes))
}

/// Another set this command builds packages from in place of grapes: the one at `url`, at the
/// version `pin` holds or else its newest, with its locks read as they are and its own seed.
/// Returns where it is and how to name it, as `github:acme/set 1d060086d60c (2026-10-30)`.
pub fn other_set(url: &str, pin: Option<&Source>) -> Result<(PathBuf, String), String> {
    let (dir, shown) = other_set_dir(url, pin)?;
    wrath_build::chain::read_only_locks();
    wrath_build::seed::set_pin(dir.join("seed.pin"));
    Ok((dir, shown))
}

fn other_set_dir(url: &str, pin: Option<&Source>) -> Result<(PathBuf, String), String> {
    let fetched = match pin {
        Some(pin) => crate::trees::fetch(pin).map(|dir| (dir, pin.clone())),
        None => crate::trees::follow(url).map(|(source, dir)| (dir, source)),
    };
    let (dir, source) = fetched.map_err(|e| format!("cannot fetch {url}: {e}"))?;
    let dir = given_dir(dir).map_err(|_| {
        format!("{url} has no recipes; packages come from a set with recipes, as grapes is")
    })?;
    check(&dir)?;
    let shown = if source.rev.is_some() {
        format!("{url} {}", shown_pin(&source))
    } else {
        url.to_owned()
    };
    Ok((dir, shown))
}

fn given_dir(dir: PathBuf) -> Result<PathBuf, String> {
    if dir.join("recipes").is_dir() {
        Ok(dir)
    } else {
        Err(format!(
            "{} has no recipes, so it isn't grapes",
            dir.display()
        ))
    }
}

fn here(cwd: &Path) -> Result<PathBuf, String> {
    if cwd.join(SET_FILE).is_file() && cwd.join("recipes").is_dir() {
        return Ok(cwd.to_path_buf());
    }
    Err(
        "there's no grapes here to build from; give one with `--source grapes=DIR`, such as a \
         checkout of it, or run from inside one"
            .to_owned(),
    )
}

/// That the set at `dir` says it needs the host API this wrath has.
fn check(dir: &Path) -> Result<(), String> {
    let file = dir.join(SET_FILE);
    let text = std::fs::read_to_string(&file).map_err(|e| {
        format!(
            "{}: {e}; a set says the version of wrath's host API it needs there",
            file.display()
        )
    })?;
    let api = needed_api(&text).map_err(|e| format!("{}: {e}", file.display()))?;
    let from_variable = std::env::var_os(GRAPES_VARIABLE)
        .and_then(|given| Path::new(&given).canonicalize().ok())
        .is_some_and(|given| dir.canonicalize().ok() == Some(given));
    let named = if from_variable {
        format!("{} (from `{GRAPES_VARIABLE}`)", dir.display())
    } else {
        dir.display().to_string()
    };
    let versions = format!("it's made for host API {api}, and this wrath has {HOST_API}");
    match api.cmp(&HOST_API) {
        std::cmp::Ordering::Equal => Ok(()),
        std::cmp::Ordering::Less => Err(format!(
            "{named} is older than this wrath: {versions}; update it, as with `jj git fetch` \
             and `jj new main@origin` in a checkout"
        )),
        std::cmp::Ordering::Greater => Err(format!(
            "{named} is newer than this wrath: {versions}; update wrath, or use a version of \
             the set made for this one"
        )),
    }
}

fn needed_api(text: &str) -> Result<u32, String> {
    let doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    match doc.get("api") {
        Some(item) => item
            .as_integer()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "`api` is a number, such as `api = 1`".to_owned()),
        None => Err("it says no `api`, the version of wrath's host API it needs".into()),
    }
}

/// The stand-in for grapes' modules when there's no grapes, which no directory is.
pub const NO_MODULES: &str = "<no grapes>/modules";

/// The modules a configuration builds on when its platform names none of its own: grapes'.
/// Without grapes, a directory that isn't there, so loading them says why with [`grapes`]'s
/// error: no other version is used in its place.
pub fn modules() -> PathBuf {
    grapes().map_or_else(|_| PathBuf::from(NO_MODULES), |dir| dir.join("modules"))
}

/// A checkout of grapes for tests that run its modules: `WRATH_GRAPES`, or one beside wrath's.
#[cfg(test)]
pub(crate) fn checkout_for_tests() -> PathBuf {
    std::env::var_os(GRAPES_VARIABLE).map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../grapes"),
        PathBuf::from,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_builder_makes_on_a_machine_is_named_by_the_store_it_links_to() {
        let made = Path::new("/wrath/work/store/abc-sys");
        assert_eq!(in_store(made), Path::new("/wrath/store/abc-sys"));
        let here = Path::new("build/work/store/abc-sys");
        assert_eq!(in_store(here), here);
        assert_eq!(machine_work(Path::new("/home/me/wrath")), None);
        assert!(machine_work(Path::new("/wrath/store/x-wrath/share/wrath")).is_some());
    }

    #[test]
    fn updating_grapes_built_from_a_given_directory_still_moves_its_pin() {
        let newest = |url: &str| {
            Ok(Source {
                url: url.to_owned(),
                rev: Some("new".to_owned()),
                hash: "sha256-new".to_owned(),
                date: None,
            })
        };
        let moved = newest_while_given(true, true, GRAPES_URL, newest)
            .unwrap()
            .unwrap();
        assert_eq!(
            (moved.url.as_str(), moved.rev.as_deref()),
            (GRAPES_URL, Some("new"))
        );
        let unused = |_: &str| -> Result<Source, String> { panic!("nothing is followed") };
        assert_eq!(
            newest_while_given(true, false, GRAPES_URL, unused),
            Ok(None)
        );
        assert_eq!(
            newest_while_given(false, true, GRAPES_URL, unused),
            Ok(None)
        );
        let offline = |_: &str| Err("offline".to_owned());
        assert_eq!(
            newest_while_given(true, true, GRAPES_URL, offline),
            Err("source `grapes`: offline".to_owned())
        );
    }

    #[test]
    fn a_pin_is_shown_by_its_short_revision_and_date() {
        let pin = |rev: Option<&str>, date: Option<&str>| Source {
            url: GRAPES_URL.to_owned(),
            rev: rev.map(str::to_owned),
            hash: "sha256-x".to_owned(),
            date: date.map(str::to_owned),
        };
        let rev = "d204e8e85e0c99a68a5b87264469d9c782b76cfc";
        assert_eq!(
            shown_pin(&pin(Some(rev), Some("2026-12-03"))),
            "d204e8e85e0c (2026-12-03)"
        );
        assert_eq!(shown_pin(&pin(Some("abc"), None)), "abc");
        assert_eq!(shown_pin(&pin(None, None)), "an unnamed version");
    }

    #[test]
    fn a_copy_of_wrath_outside_the_store_builds_into_the_machines_store() {
        let installed = Path::new("/wrath/store/x-wrath/share/wrath");
        let copied = Path::new("/home/me/wrath-1234/share/wrath");
        let checkout = Path::new("/home/me/wrath");
        assert!(uses_machine_store(installed, true));
        assert!(uses_machine_store(installed, false));
        assert!(uses_machine_store(copied, true));
        assert!(!uses_machine_store(copied, false));
        assert!(!uses_machine_store(checkout, true));
        assert!(!uses_machine_store(Path::new("."), true));
    }

    fn set(dir: &Path, api: &str) {
        std::fs::create_dir_all(dir.join("recipes")).unwrap();
        std::fs::write(dir.join(SET_FILE), api).unwrap();
    }

    fn config(system: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("system.toml"), system).unwrap();
        dir
    }

    #[test]
    fn a_directory_given_for_the_command_wins_over_the_configuration() {
        let config = config("[sources.grapes]\nurl = \"github:acme/grapes\"\n");
        let given = Path::new("/checkouts/grapes");
        assert_eq!(
            origin(Some(given), Some(config.path())),
            Origin::Given(given.to_path_buf())
        );
    }

    #[test]
    fn a_configuration_builds_on_the_grapes_it_declares() {
        let config = config("[sources.grapes]\nurl = \"github:acme/grapes\"\n");
        assert_eq!(
            origin(None, Some(config.path())),
            Origin::Configured("github:acme/grapes".into())
        );
    }

    #[test]
    fn a_configuration_declaring_no_grapes_builds_on_wraths() {
        let config = config("[system]\nhostname = \"a\"\n");
        assert_eq!(
            origin(None, Some(config.path())),
            Origin::Configured(GRAPES_URL.into())
        );
    }

    #[test]
    fn without_a_configuration_grapes_is_the_checkout_the_command_runs_in() {
        assert_eq!(origin(None, None), Origin::Here);
        let dir = tempfile::tempdir().unwrap();
        set(dir.path(), &format!("api = {HOST_API}\n"));
        assert_eq!(here(dir.path()).unwrap(), dir.path());
        let elsewhere = tempfile::tempdir().unwrap();
        let error = here(elsewhere.path()).unwrap_err();
        assert!(error.contains("--source grapes=DIR"), "{error}");
    }

    #[test]
    fn a_given_directory_is_noted_only_where_the_lock_pins_another_grapes() {
        let config = config("[system]\nhostname = \"a\"\n");
        assert_eq!(grapes_pin(config.path()), None);
        let mut lock = wrath_model::Lock::default();
        lock.sources.insert(
            "grapes".into(),
            wrath_model::Source {
                url: GRAPES_URL.into(),
                rev: Some("0123456".into()),
                hash: "sha256-x".into(),
                date: None,
            },
        );
        std::fs::write(config.path().join("wrath.lock"), lock.to_toml()).unwrap();
        assert!(grapes_pin(config.path()).is_some());
    }

    fn pin(url: &str, rev: &str) -> Source {
        Source {
            url: url.into(),
            rev: Some(rev.into()),
            hash: format!("sha256-{rev}"),
            date: None,
        }
    }

    #[test]
    fn a_lock_written_again_keeps_grapes_pin_unless_the_configuration_declares_one() {
        let mut previous = Lock::default();
        previous
            .sources
            .insert(GRAPES_SOURCE.into(), pin(GRAPES_URL, "aaaaaaa"));

        let mut sources = BTreeMap::new();
        keep_pin(&mut sources, Some(&previous));
        assert_eq!(sources[GRAPES_SOURCE], pin(GRAPES_URL, "aaaaaaa"));

        let declared = pin("github:acme/grapes", "bbbbbbb");
        let mut sources = BTreeMap::from([(GRAPES_SOURCE.to_owned(), declared.clone())]);
        keep_pin(&mut sources, Some(&previous));
        assert_eq!(sources[GRAPES_SOURCE], declared);

        let mut sources = BTreeMap::new();
        keep_pin(&mut sources, None);
        assert!(sources.is_empty());
    }

    #[test]
    fn wrath_is_built_from_a_given_tree_then_the_pinned_one_then_the_running_one() {
        let config = config("[system]\nhostname = \"a\"\n");
        let pinned = tempfile::tempdir().unwrap();
        let running = Path::new("/run/wrath-tree");
        let given = Path::new("/src/wrath");
        assert_eq!(
            wrath_tree(None, Some(config.path()), running),
            Ok(running.to_path_buf())
        );
        assert_eq!(wrath_tree(None, None, running), Ok(running.to_path_buf()));
        let mut lock = Lock::default();
        let url = format!("path:{}", pinned.path().display());
        lock.sources
            .insert(wrath_model::WRATH_SOURCE.into(), pin(&url, "aaaaaaa"));
        std::fs::write(config.path().join("wrath.lock"), lock.to_toml()).unwrap();
        assert_eq!(
            wrath_tree(None, Some(config.path()), running),
            Ok(pinned.path().to_path_buf())
        );
        assert_eq!(
            wrath_tree(Some(given), Some(config.path()), running),
            Ok(given.to_path_buf())
        );
    }

    #[test]
    fn a_grapes_checkout_the_command_runs_in_wins_unless_a_configuration_is_named() {
        let checkout = tempfile::tempdir().unwrap();
        set(checkout.path(), &format!("api = {HOST_API}\n"));
        let elsewhere = tempfile::tempdir().unwrap();
        let config = Path::new("/etc/wrath");
        assert_eq!(building_for(Some(config), false, checkout.path()), None);
        assert_eq!(
            building_for(Some(config), true, checkout.path()).as_deref(),
            Some(config)
        );
        assert_eq!(
            building_for(Some(config), false, elsewhere.path()).as_deref(),
            Some(config)
        );
    }

    /// A running system built with grapes at `built_with`, or from a checkout with `None`, and a
    /// configuration whose lock pins `pinned`.
    fn machine(
        built_with: Option<Source>,
        pinned: Source,
    ) -> (tempfile::TempDir, tempfile::TempDir) {
        let running = tempfile::tempdir().unwrap();
        let mut model = wrath_model::Model::default();
        model
            .sources
            .extend(built_with.map(|s| (GRAPES_SOURCE.to_owned(), s)));
        let file = running.path().join(RUNNING_MODEL);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, model.canonical()).unwrap();
        let copy = running.path().join(GRAPES_LINK);
        set(&copy, &format!("api = {HOST_API}\n"));
        for sub in ["styles", "modules"] {
            std::fs::create_dir_all(copy.join(sub)).unwrap();
        }
        std::fs::write(copy.join("seed.pin"), "").unwrap();
        let config = config("[system]\nhostname = \"a\"\n");
        let mut lock = Lock::default();
        lock.sources.insert(GRAPES_SOURCE.into(), pinned);
        std::fs::write(config.path().join("wrath.lock"), lock.to_toml()).unwrap();
        (running, config)
    }

    #[test]
    fn a_system_built_with_the_pinned_wrath_says_so_and_no_other_does() {
        let pin = pin(WRATH_URL, "aaaaaaa");
        let system = tempfile::tempdir().unwrap();
        let file = system.path().join(RUNNING_MODEL);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert!(!built_with(system.path(), &pin));
        let built = |source: Source| {
            let mut model = wrath_model::Model::default();
            model
                .sources
                .insert(wrath_model::WRATH_SOURCE.to_owned(), source);
            std::fs::write(&file, model.canonical()).unwrap();
        };
        built(pin.clone());
        assert!(built_with(system.path(), &pin));
        built(self::pin(WRATH_URL, "bbbbbbb"));
        assert!(!built_with(system.path(), &pin));
        built(self::pin("github:acme/wrath", "aaaaaaa"));
        assert!(!built_with(system.path(), &pin));
    }

    #[test]
    fn an_installed_wrath_hands_over_to_the_pinned_one_unless_the_system_has_it() {
        let config = config("[system]\nhostname = \"a\"\n");
        let system = tempfile::tempdir().unwrap();
        let installed = Path::new("/wrath/store/aaaa-wrath/share/wrath");
        let checkout = Path::new("/home/someone/wrath");
        let on = |running| pinned_instead_on(config.path(), running, system.path());
        // Nothing pinned yet.
        assert_eq!(on(installed), None);

        let pin = pin(WRATH_URL, "aaaaaaa");
        let mut lock = Lock::default();
        lock.sources
            .insert(wrath_model::WRATH_SOURCE.into(), pin.clone());
        std::fs::write(config.path().join("wrath.lock"), lock.to_toml()).unwrap();
        assert_eq!(on(installed), Some(pin.clone()));
        assert_eq!(on(checkout), None);

        let file = system.path().join(RUNNING_MODEL);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut model = wrath_model::Model::default();
        model
            .sources
            .insert(wrath_model::WRATH_SOURCE.to_owned(), pin);
        std::fs::write(&file, model.canonical()).unwrap();
        assert_eq!(on(installed), None);
    }

    #[test]
    fn a_carried_configuration_is_read_only_by_whoever_may() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path();
        assert_eq!(carried_configuration(config), None);
        fs::create_dir(config.join("roles")).unwrap();
        fs::write(config.join("roles/web.toml"), "").unwrap();
        assert_eq!(carried_configuration(config).as_deref(), Some(config));
        fs::remove_file(config.join("roles/web.toml")).unwrap();
        let system = config.join("system.toml");
        fs::write(&system, "").unwrap();
        assert_eq!(carried_configuration(config).as_deref(), Some(config));
        fs::set_permissions(&system, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it whatever its mode.
        if fs::read(&system).is_err() {
            assert_eq!(carried_configuration(config), None);
        }
    }

    #[test]
    fn the_grapes_a_system_carries_is_used_only_where_the_lock_pins_that_version() {
        let pin = pin(GRAPES_URL, "aaaaaaa");
        let (running, config) = machine(Some(pin.clone()), pin.clone());
        let (dir, used) = running_copy(config.path(), GRAPES_URL, running.path()).unwrap();
        assert_eq!(dir, running.path().join(GRAPES_LINK));
        assert_eq!(used, pin);

        let (running, config) = machine(Some(pin.clone()), self::pin(GRAPES_URL, "bbbbbbb"));
        assert_eq!(
            running_copy(config.path(), GRAPES_URL, running.path()),
            None
        );

        let (running, config) = machine(None, pin.clone());
        assert_eq!(
            running_copy(config.path(), GRAPES_URL, running.path()),
            None
        );

        let (running, config) = machine(Some(pin.clone()), pin.clone());
        assert_eq!(
            running_copy(config.path(), "github:acme/grapes", running.path()),
            None
        );

        let (running, config) = machine(Some(pin.clone()), pin);
        std::fs::remove_dir(running.path().join(GRAPES_LINK).join("modules")).unwrap();
        assert_eq!(
            running_copy(config.path(), GRAPES_URL, running.path()),
            None
        );
    }

    #[test]
    fn a_given_directory_without_recipes_isnt_grapes() {
        let dir = tempfile::tempdir().unwrap();
        let error = given_dir(dir.path().to_path_buf()).unwrap_err();
        assert!(error.contains("has no recipes"), "{error}");
    }

    #[test]
    fn a_set_needing_another_host_api_says_so_before_anything_runs() {
        let dir = tempfile::tempdir().unwrap();
        set(dir.path(), &format!("api = {}\n", HOST_API + 1));
        let error = check(dir.path()).unwrap_err();
        assert!(error.contains("newer than this wrath"), "{error}");
        assert!(error.contains("update wrath"), "{error}");
        set(dir.path(), &format!("api = {}\n", HOST_API - 1));
        let error = check(dir.path()).unwrap_err();
        assert!(error.contains("older than this wrath"), "{error}");
        assert!(error.contains("update it"), "{error}");
        set(dir.path(), &format!("api = {HOST_API}\n"));
        assert!(check(dir.path()).is_ok());
        set(dir.path(), "name = \"grapes\"\n");
        assert!(check(dir.path()).unwrap_err().contains("says no `api`"));
        std::fs::remove_file(dir.path().join(SET_FILE)).unwrap();
        assert!(check(dir.path()).unwrap_err().contains("host API it needs"));
    }

    #[test]
    fn another_set_is_built_from_when_it_has_recipes_for_this_wrath() {
        let set = tempfile::tempdir().unwrap();
        let url = format!("path:{}", set.path().display());
        let error = other_set_dir(&url, None).unwrap_err();
        assert_eq!(
            error,
            format!("{url} has no recipes; packages come from a set with recipes, as grapes is")
        );
        std::fs::create_dir(set.path().join("recipes")).unwrap();
        std::fs::write(set.path().join(SET_FILE), format!("api = {HOST_API}\n")).unwrap();
        let (dir, shown) = other_set_dir(&url, None).unwrap();
        assert_eq!((dir.as_path(), shown.as_str()), (set.path(), url.as_str()));
        std::fs::write(set.path().join(SET_FILE), "api = 1\n").unwrap();
        assert!(other_set_dir(&url, None).unwrap_err().contains("host API"));
    }
}
