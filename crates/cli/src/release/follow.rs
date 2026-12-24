//! Following releases on a machine whose configuration lists `updates.signed_by`: which release
//! to apply, its configuration fetched and checked, and what's kept once it's applied.

use std::cell::OnceCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use wrath_build::whole;
use wrath_eval::Value;
use wrath_model::Model;

use super::accept::{self, Accepted, Choice, Decision, Found, Rules};
use super::after;
use super::halt::HaltFile;
use super::make::sig_file;
use super::record::Release;
use super::signature::Key;
use super::soak::{self, State, Taken};
use crate::config_from::{self, ConfigFrom};
use crate::trees::{self, Origin};
use crate::upgrade::{self, Kind};

/// What the machine has accepted, kept outside generations.
const ACCEPTED: &str = "wrath/system/release.json";
/// Records refused because another one was accepted under the same serial.
const EVIDENCE: &str = "wrath/system/release-evidence";
/// The branch of the followed repository releases are kept on, unless `updates.releases` says.
const BRANCH: &str = "wrath-releases";
/// The most of a record or its signatures read, so whoever keeps releases can't fill memory.
const MOST_BYTES: u64 = 1 << 20;
/// The most releases looked at, newest first.
const MOST_RELEASES: usize = 1000;
/// What a wrath that hands this command over to the one the lock pins passes it: the release it
/// chose, so the other one acts on that and never chooses again.
const HANDED: &str = "WRATH_RELEASE";

/// The release this command applies, once it's chosen.
static CHOSEN: OnceLock<Chosen> = OnceLock::new();
/// The keys the release's configuration lists, once it's evaluated.
static LISTED: OnceLock<Vec<String>> = OnceLock::new();

#[derive(serde::Serialize, serde::Deserialize)]
struct Chosen {
    serial: u64,
    issued: i64,
    commit: String,
    hash: String,
    /// The system it pins for this machine.
    system: String,
    /// The keys the running configuration lists, to see which the release retires.
    signed_by: Vec<String>,
    /// Where the machine follows, and the configuration the release pins for it.
    from: String,
    config: PathBuf,
}

/// What a machine needs to follow releases, from its running configuration.
pub(crate) struct Settings {
    pub signed_by: Vec<String>,
    pub signatures: usize,
    pub halted_by: Vec<String>,
    releases: Option<String>,
    warn_days: i64,
    /// `updates.soak` in seconds, on a machine that goes first.
    soak: Option<u64>,
    /// `updates.after`: the machines that have to call a release good first.
    after: Vec<String>,
    /// `updates.over` in seconds: how long the machines that waited are spread over.
    over: Option<u64>,
}

/// The strings `model` lists for `option`, or none when it has no such list.
pub(crate) fn listed(model: &Model, option: &str) -> Vec<String> {
    let Some(Value::List(items)) = model.options.get(option) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::Str(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

impl Settings {
    pub(crate) fn of(model: &Model) -> Option<Settings> {
        let signed_by = listed(model, "updates.signed_by");
        if signed_by.is_empty() {
            return None;
        }
        let int = |name: &str, default: i64| match model.options.get(name) {
            Some(Value::Int(n)) => *n,
            _ => default,
        };
        let releases = match model.options.get("updates.releases") {
            Some(Value::Str(url)) => Some(url.clone()),
            _ => None,
        };
        let seconds = |name: &str| match model.options.get(name) {
            Some(Value::Str(text)) => crate::generations::parse_duration(text).ok(),
            _ => None,
        };
        Some(Settings {
            signed_by,
            signatures: usize::try_from(int("updates.signatures", 1)).unwrap_or(1),
            halted_by: listed(model, "updates.halted_by"),
            releases,
            warn_days: int("updates.release_warn", 30),
            soak: seconds("updates.soak"),
            after: listed(model, "updates.after"),
            over: seconds("updates.over"),
        })
    }
}

/// What following releases leaves the command to do.
pub(crate) enum Next {
    /// Act on the configuration in this directory, the chosen release's.
    Config(PathBuf),
    /// Nothing to apply now; the outcome is kept already.
    Done(ExitCode),
}

/// What a command does with the release it acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum For {
    /// The upgrade timer's: nothing to apply is an outcome to keep.
    Automatic,
    /// Switches the machine to it, by hand.
    Applying,
    /// Only reads it, such as `plan`.
    Reading,
}

/// Whether the running configuration follows releases.
pub(crate) fn follows_releases(model: &Model) -> bool {
    Settings::of(model).is_some()
}

/// Chooses the release a machine following `from` with `model` running applies, and fetches its
/// configuration. An automatic upgrade with nothing to apply keeps why and stops; anything else
/// acts on the release the machine took last when nothing newer passes, but never switches back
/// to one that was halted.
pub(crate) fn resolve(model: &Model, from: &str, what: For) -> Result<Next, String> {
    let settings = Settings::of(model).ok_or("this machine follows no releases")?;
    let root = Path::new("/");
    let (repository, _) = config_from::split_dir(from);
    let given = crate::machine::Given::read(Path::new(crate::machine::MACHINE_FILE))?;
    let name = crate::machine::name(&given).ok_or("this machine has no name to find it by")?;
    let found = found(&releases_url(repository, settings.releases.as_deref())?);
    if found.is_err() && what == For::Automatic && settings.soak.is_some() {
        soak::missed(root)?;
    }
    let found = found?;
    let accepted = read_accepted(root)?;
    let rules = Rules {
        name: &name,
        repository,
        signed_by: &settings.signed_by,
        signatures: settings.signatures,
        halted_by: &settings.halted_by,
        waits: &|_, _| None,
    };
    let mut decision = accept::choose(&found, accepted.as_ref(), &rules, now())?;
    let asked = OnceCell::new();
    let others_wait = |serial: u64, hash: &str| {
        if settings.after.is_empty() {
            return None;
        }
        let answers = asked.get_or_init(|| after::ask(&settings.after));
        after::waits(answers, serial, hash)
            .or_else(|| after::later(answers, (serial, hash), (&name, settings.over?), now()))
    };
    if what == For::Automatic {
        let stays = soaks(root, &settings, &found, accepted.as_ref(), &name, &decision)?;
        let waits = |serial: u64, hash: &str| match &stays {
            Some(why) => Some(format!("comes later: {why}")),
            None => others_wait(serial, hash),
        };
        let rules = Rules {
            waits: &waits,
            ..rules
        };
        decision = accept::choose(&found, accepted.as_ref(), &rules, now())?;
    } else if what == For::Applying
        && let Choice::Take { release, hash } = &decision.choice
        && !release.urgent
    {
        // By hand it doesn't wait.
        let soaks = settings.soak.and_then(|_| soak::left(root));
        let why = soaks.map(|left| format!("comes later: {left}"));
        if let Some(why) = why.or_else(|| others_wait(release.serial, hash)) {
            crate::style::note(&format!("on its own, release {} {why}", release.serial));
        }
    }
    warn(&decision);
    for (serial, why) in &decision.refused {
        if why.contains("signed two releases") {
            keep_evidence(root, *serial, &found);
        }
    }
    let (release, hash) = match decision.choice {
        Choice::Take { release, hash } => (release, hash),
        _ if what == For::Automatic => {
            let (kind, message) = outcome(&decision, accepted.as_ref(), settings.warn_days);
            return Ok(Next::Done(stop(root, kind, &message)));
        }
        _ => {
            let accepted = accepted.ok_or_else(|| match &decision.choice {
                Choice::Wait(why) | Choice::Held(why) => format!("no release to act on yet: {why}"),
                _ => "no release this machine takes has been found".to_owned(),
            })?;
            let taken = accepted
                .among(&found)
                .ok_or_else(|| format!("release {} isn't there any more", accepted.serial))?;
            let release = Release::parse(&String::from_utf8_lossy(&taken.record))?;
            if what == For::Applying
                && let Some(why) = halted(&decision, accepted.serial)
                && !runs(&release, &name)
            {
                return Err(format!(
                    "release {}, the last this machine took, {why}\n\
                     help: make a new release for it to go to",
                    release.serial
                ));
            }
            (release, accepted.hash.clone())
        }
    };
    take(release, hash, &name, settings.signed_by, from).map(Next::Config)
}

/// On a machine that goes first, notes how it gets on with the release it took last. Gives why it
/// should stay on that one for now, when it should.
fn soaks(
    root: &Path,
    settings: &Settings,
    found: &[Found],
    accepted: Option<&Accepted>,
    name: &str,
    decision: &Decision,
) -> Result<Option<String>, String> {
    let Some(soak) = settings.soak else {
        soak::forget(root)?;
        return Ok(None);
    };
    let Some((accepted, taken)) = accepted.and_then(|a| Some((a, a.among(found)?))) else {
        return Ok(None);
    };
    let release = Release::parse(&String::from_utf8_lossy(&taken.record))?;
    let state = if let Some(why) = halted(decision, accepted.serial) {
        State::Unwell(format!("it {why}"))
    } else if runs(&release, name) {
        soak::health()
    } else if let Some(pinned) = release.systems.get(name)
        && crate::switching::didnt_boot(Path::new(&pinned.system))
    {
        State::NotBooted
    } else {
        State::Elsewhere
    };
    let taken = Taken {
        serial: accepted.serial,
        hash: &accepted.hash,
    };
    soak::look(root, taken, state, soak)
}

/// Notes that switching to the chosen release, whose configuration is `model`, failed on a machine
/// that goes first.
pub(crate) fn switch_failed(model: &Model) {
    let goes_first = Settings::of(model).is_some_and(|settings| settings.soak.is_some());
    let Some(chosen) = CHOSEN.get().filter(|_| goes_first) else {
        return;
    };
    let taken = Taken {
        serial: chosen.serial,
        hash: &chosen.hash,
    };
    if let Err(e) = soak::failed(Path::new("/"), taken) {
        crate::style::warning(&e);
    }
}

/// Shows what the releases passed over and their halts have to say.
fn warn(decision: &Decision) {
    let said = [&decision.refused, &decision.halted, &decision.ignored];
    for (serial, why) in said.into_iter().flatten() {
        crate::style::warning(&format!("release {serial} {why}"));
    }
}

/// By whom and why release `serial` was halted, when it was.
fn halted(decision: &Decision, serial: u64) -> Option<&str> {
    decision
        .halted
        .iter()
        .find(|(halted, _)| *halted == serial)
        .map(|(_, why)| why.as_str())
}

/// Whether the system that runs is the one `release` pins for `name`.
fn runs(release: &Release, name: &str) -> bool {
    let Some(pinned) = release.systems.get(name) else {
        return false;
    };
    fs::canonicalize("/run/system").is_ok_and(|running| running == Path::new(&pinned.system))
}

/// Fetches the configuration `release` pins for `name` and keeps it as the one this command
/// acts on, with `signed_by` the keys it was checked against.
fn take(
    release: Release,
    hash: String,
    name: &str,
    signed_by: Vec<String>,
    from: &str,
) -> Result<PathBuf, String> {
    let pinned = release.systems[name].clone();
    println!(
        "release {}, commit {}",
        release.serial,
        short(&release.commit)
    );
    let config = configuration(&release, &pinned.configuration)?;
    choose(Chosen {
        serial: release.serial,
        issued: release.issued,
        commit: release.commit,
        hash,
        system: pinned.system,
        signed_by,
        from: from.to_owned(),
        config: config.clone(),
    });
    Ok(config)
}

/// What install checks releases against: the keys the system it runs from lists, or those in a
/// file, never what the repository it installs from says.
pub(crate) struct Trust<'a> {
    pub keys: Option<&'a Path>,
    pub signatures: usize,
    /// Where releases are kept, when given.
    pub releases: Option<&'a str>,
}

/// Chooses the newest release of `from` that passes for the machine `name` (or for the only
/// machine releases name), and fetches its configuration to install. The machine starts with it
/// accepted, so nothing older can follow.
pub(crate) fn for_install(
    from: &str,
    name: Option<&str>,
    trust: &Trust,
) -> Result<PathBuf, String> {
    let mut settings = match trust.keys {
        Some(file) => Settings {
            signed_by: read_keys(file)?,
            signatures: trust.signatures,
            halted_by: Vec::new(),
            releases: None,
            warn_days: 0,
            soak: None,
            after: Vec::new(),
            over: None,
        },
        None => crate::switching::running_model()
            .and_then(|path| crate::read_model(&path).ok())
            .as_ref()
            .and_then(Settings::of)
            .ok_or(
                "the system this runs lists no `updates.signed_by` to check releases against\n\
                 help: give the keys with `--signed-by FILE`, or boot an image whose configuration \
                 lists them",
            )?,
    };
    if let Some(releases) = trust.releases {
        settings.releases = Some(releases.to_owned());
    }
    if settings.signed_by.len() < settings.signatures {
        return Err(format!(
            "{} signatures can't come from {} keys",
            settings.signatures,
            settings.signed_by.len()
        ));
    }
    let (repository, _) = config_from::split_dir(from);
    let found = found(&releases_url(repository, settings.releases.as_deref())?)?;
    let name = match name {
        Some(name) => name.to_owned(),
        None => only_machine(&found)?,
    };
    let rules = Rules {
        name: &name,
        repository,
        signed_by: &settings.signed_by,
        signatures: settings.signatures,
        halted_by: &settings.halted_by,
        waits: &|_, _| None,
    };
    let decision = accept::choose(&found, None, &rules, now())?;
    warn(&decision);
    match decision.choice {
        Choice::Take { release, hash } => take(release, hash, &name, Vec::new(), from),
        Choice::Wait(why) | Choice::Held(why) => Err(format!("no release to install yet: {why}")),
        Choice::Nothing => Err(format!("no release of `{repository}` passes for `{name}`")),
    }
}

/// The public keys in `file`, one per line, each checked; blank lines and `#` comments left out.
fn read_keys(file: &Path) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| match Key::parse(line) {
            Ok(_) => Ok(line.to_owned()),
            Err(e) => Err(format!("{}: {e}", file.display())),
        })
        .collect()
}

/// The one machine the releases found pin systems for, when there's only one.
fn only_machine(found: &[Found]) -> Result<String, String> {
    let names: std::collections::BTreeSet<String> = found
        .iter()
        .filter_map(|f| Release::parse(&String::from_utf8_lossy(&f.record)).ok())
        .flat_map(|release| release.systems.into_keys())
        .collect();
    match names.len() {
        1 => Ok(names.into_iter().next().unwrap_or_default()),
        0 => Err("no releases found where they're kept".to_owned()),
        _ => Err(format!(
            "releases pin systems for {}; say which this machine is with `--name`",
            names.into_iter().collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Whether this command acts on a release it chose.
pub(crate) fn chosen() -> bool {
    CHOSEN.get().is_some()
}

fn choose(chosen: Chosen) {
    config_from::set(ConfigFrom::Url {
        url: chosen.from.clone(),
        rev: Some(chosen.commit.clone()),
        date: None,
        release: Some(chosen.serial),
    });
    let _ = CHOSEN.set(chosen);
}

/// The release the wrath that handed this command over chose, which this one then acts on, and
/// its configuration. Only a handed-over command takes one.
pub(crate) fn handed(handed_over: bool) -> Result<Option<PathBuf>, String> {
    let Some(text) = std::env::var_os(HANDED).filter(|_| handed_over) else {
        return Ok(None);
    };
    let chosen: Chosen =
        serde_json::from_str(&text.to_string_lossy()).map_err(|e| format!("{HANDED}: {e}"))?;
    let config = chosen.config.clone();
    choose(chosen);
    Ok(Some(config))
}

/// What handing this command over to another wrath passes it, when a release was chosen: the
/// release, in the environment, and its configuration as the one to act on, so the other wrath
/// never fetches anything itself. One that knows nothing of releases then has no URL to follow
/// and stops.
pub(crate) fn handing_over() -> Option<(Vec<String>, (&'static str, String))> {
    let chosen = CHOSEN.get()?;
    let args = vec!["-C".to_owned(), chosen.config.display().to_string()];
    let json = serde_json::to_string(chosen).ok()?;
    Some((args, (HANDED, json)))
}

/// Refuses `system`, built from `model`, when it isn't the one the chosen release pins: what the
/// machine built from the release's configuration has to be what was signed.
pub(crate) fn check_system(system: &Path, model: &Model) -> Result<(), String> {
    let Some(chosen) = CHOSEN.get() else {
        return Ok(());
    };
    let listed = Settings::of(model).map(|s| s.signed_by).unwrap_or_default();
    let _ = LISTED.set(listed);
    if system == Path::new(&chosen.system) {
        return Ok(());
    }
    Err(format!(
        "release {} pins {} for this machine, but its configuration builds {} here",
        chosen.serial,
        chosen.system,
        system.display()
    ))
}

/// Keeps the chosen release as accepted, once applying it is done, with the keys it retires:
/// those the running configuration lists and the release's doesn't.
pub(crate) fn accepted() -> Result<(), String> {
    accepted_at(Path::new("/"))
}

/// Keeps the chosen release as accepted on the machine whose root is `root`.
pub(crate) fn accepted_at(root: &Path) -> Result<(), String> {
    let (Some(chosen), Some(listed)) = (CHOSEN.get(), LISTED.get()) else {
        return Ok(());
    };
    let mut retired = read_accepted(root)?.map(|a| a.retired).unwrap_or_default();
    let now_listed: Vec<Key> = listed
        .iter()
        .filter_map(|line| Key::parse(line).ok())
        .collect();
    for line in &chosen.signed_by {
        let gone = Key::parse(line).is_ok_and(|key| !now_listed.contains(&key));
        if gone && !retired.contains(line) {
            retired.push(line.clone());
        }
    }
    let accepted = Accepted {
        serial: chosen.serial,
        issued: chosen.issued,
        hash: chosen.hash.clone(),
        retired,
    };
    let path = root.join(ACCEPTED);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(&accepted).map_err(|e| e.to_string())?;
    whole::write(&path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))
}

/// What `upgrade::finish` says of an upgrade to the chosen release, when there is one.
pub(crate) fn done_message() -> Option<String> {
    let chosen = CHOSEN.get()?;
    Some(format!(
        "up to date with release {}, commit {}",
        chosen.serial,
        short(&chosen.commit)
    ))
}

/// Where releases of `repository` are kept: `releases` when the configuration says, or else
/// the releases branch of a GitHub repository.
fn releases_url(repository: &str, releases: Option<&str>) -> Result<String, String> {
    if let Some(releases) = releases {
        return Ok(releases.to_owned());
    }
    match trees::origin(repository)? {
        Origin::GitHub { owner, repo, .. } => Ok(format!("github:{owner}/{repo}/{BRANCH}")),
        _ => Err(format!(
            "releases of `{repository}` are kept somewhere `updates.releases` has to say"
        )),
    }
}

/// The releases kept at `url`: each `SERIAL.toml`, with `SERIAL.toml.sig` beside it, and
/// `SERIAL.halt` with its own `.sig` when it was halted.
fn found(url: &str) -> Result<Vec<Found>, String> {
    let dir = match trees::origin(url)? {
        Origin::Path(dir) => dir,
        _ => trees::follow(url)?.1,
    };
    found_in(&dir)
}

/// The releases in `dir`.
pub(crate) fn found_in(dir: &Path) -> Result<Vec<Found>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // Only `1042.toml`, so no two files can claim one serial.
    let mut serials: Vec<u64> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let serial: u64 = name.strip_suffix(".toml")?.parse().ok()?;
            (name == format!("{serial}.toml")).then_some(serial)
        })
        .collect();
    serials.sort_unstable_by(|a, b| b.cmp(a));
    serials.truncate(MOST_RELEASES);
    let mut found = Vec::new();
    for serial in serials {
        let file = dir.join(format!("{serial}.toml"));
        let Some(record) = read_at_most(&file) else {
            crate::style::warning(&format!(
                "release {serial} is too big to read, or unreadable"
            ));
            continue;
        };
        found.push(Found {
            serial,
            record,
            signatures: signatures_beside(&file),
            halt: halt_beside(&file),
        });
    }
    Ok(found)
}

/// The halt beside the release at `file`, when there is one.
pub(super) fn halt_beside(file: &Path) -> Option<HaltFile> {
    let file = file.with_extension("halt");
    let record = read_at_most(&file);
    if record.is_none() && file.exists() {
        crate::style::warning(&format!(
            "{} is too big to read, or unreadable",
            file.display()
        ));
    }
    Some(HaltFile {
        record: record?,
        signatures: signatures_beside(&file),
    })
}

/// What the `.sig` file beside `file` holds, empty when there's none to read.
fn signatures_beside(file: &Path) -> String {
    let signatures = read_at_most(&sig_file(file)).unwrap_or_default();
    String::from_utf8_lossy(&signatures).into_owned()
}

/// The file at `path`, when it's there and no bigger than [`MOST_BYTES`].
fn read_at_most(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MOST_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MOST_BYTES).then_some(bytes)
}

/// The configuration `release` pins, in `dir` of its repository, checked against its `tree`.
fn configuration(release: &Release, dir: &str) -> Result<PathBuf, String> {
    let source = wrath_model::Source {
        url: release.repository.clone(),
        rev: Some(release.commit.clone()),
        hash: release.tree.clone(),
        date: None,
    };
    let tree = trees::fetch(&source).map_err(|e| {
        format!(
            "release {}: commit {}: {e}",
            release.serial,
            short(&release.commit)
        )
    })?;
    // A directory is used in place, so nothing checked it yet.
    if matches!(trees::origin(&release.repository)?, Origin::Path(_)) {
        let hash = trees::tree_hash(&tree)?;
        if hash != release.tree {
            return Err(format!(
                "release {}: `{}` isn't the tree it was made from",
                release.serial, release.repository
            ));
        }
    }
    let config = match dir {
        "" => tree,
        dir => tree.join(dir),
    };
    if !config.is_dir() {
        return Err(format!(
            "release {} has no configuration `{dir}`",
            release.serial
        ));
    }
    Ok(config)
}

/// Why an automatic upgrade took no release, with a warning when releases stopped coming: by the
/// release it took last, since a record nobody signed says nothing of that.
fn outcome(decision: &Decision, accepted: Option<&Accepted>, warn_days: i64) -> (Kind, String) {
    let why = match &decision.choice {
        Choice::Wait(why) | Choice::Held(why) => Some(why),
        Choice::Take { .. } | Choice::Nothing => None,
    };
    if let Some(accepted) = accepted
        && let Some(halted) = halted(decision, accepted.serial)
    {
        let message = format!(
            "release {}, the last this machine took, {halted}; it stays there until there's a \
             newer one{}",
            accepted.serial,
            why.map(|why| format!("; {why}")).unwrap_or_default()
        );
        return (Kind::Held, message);
    }
    match &decision.choice {
        Choice::Wait(why) => return (Kind::Waiting, why.clone()),
        Choice::Held(why) => return (Kind::Held, why.clone()),
        Choice::Take { .. } | Choice::Nothing => {}
    }
    let but = match decision.halted.first() {
        Some((serial, why)) => format!("; release {serial} {why}"),
        None => String::new(),
    };
    let (kind, message) = match accepted.map(|accepted| (now() - accepted.issued) / 86_400) {
        None => (
            Kind::Held,
            "no release this machine takes has been found where they're kept".to_owned(),
        ),
        Some(days) if days > warn_days => (
            Kind::Held,
            format!(
                "no new release for {days} days: where releases are kept may be holding them \
                     back"
            ),
        ),
        Some(_) => (Kind::Done, "no newer release to take".to_owned()),
    };
    (kind, message + &but)
}

/// Keeps why an automatic upgrade took no release.
fn stop(root: &Path, kind: Kind, message: &str) -> ExitCode {
    println!("{message}");
    if let Err(e) = upgrade::keep(root, kind, message) {
        crate::style::warning(&e);
    }
    ExitCode::SUCCESS
}

fn keep_evidence(root: &Path, serial: u64, found: &[Found]) {
    let Some(found) = found.iter().find(|f| f.serial == serial) else {
        return;
    };
    let hash = accept::hash(&found.record);
    let dir = root.join(EVIDENCE);
    let path = dir.join(format!("{serial}-{hash}.toml"));
    let _ = fs::create_dir_all(&dir);
    let _ = whole::write(&path, &found.record);
    let _ = whole::write(
        &path.with_extension("toml.sig"),
        found.signatures.as_bytes(),
    );
}

/// What the machine at `root` accepted, refusing to go on when that can't be read: going on
/// would take any older release.
fn read_accepted(root: &Path) -> Result<Option<Accepted>, String> {
    let path = root.join(ACCEPTED);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_str(&text).map(Some).map_err(|e| {
        format!(
            "{}: {e}; fix or remove it once you know which release runs",
            path.display()
        )
    })
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_are_on_a_branch_of_a_github_repository() {
        assert_eq!(
            releases_url("github:acme/fleet", None).unwrap(),
            "github:acme/fleet/wrath-releases"
        );
        assert_eq!(
            releases_url("github:acme/fleet/main", None).unwrap(),
            "github:acme/fleet/wrath-releases"
        );
        assert_eq!(
            releases_url("path:/srv/fleet", Some("path:/srv/releases")).unwrap(),
            "path:/srv/releases"
        );
        assert!(releases_url("path:/srv/fleet", None).is_err());
    }

    #[test]
    fn finds_releases_by_serial_with_their_signatures() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("1.toml"), "one").unwrap();
        fs::write(dir.path().join("1.toml.sig"), "sig").unwrap();
        fs::write(dir.path().join("2.toml"), "two").unwrap();
        fs::write(dir.path().join("README.md"), "about").unwrap();
        let mut found = found(&format!("path:{}", dir.path().display())).unwrap();
        found.sort_by_key(|f| f.serial);
        let seen: Vec<_> = found
            .iter()
            .map(|f| (f.serial, f.signatures.as_str()))
            .collect();
        assert_eq!(seen, [(1, "sig"), (2, "")]);
    }

    #[test]
    fn install_picks_the_only_machine_releases_name() {
        use crate::release::record::tests::text;
        let found = |text: String, serial| Found {
            serial,
            record: text.into_bytes(),
            signatures: String::new(),
            halt: None,
        };
        let one = text(1, "2026-12-16T10:00:00Z");
        assert_eq!(only_machine(&[found(one.clone(), 1)]).unwrap(), "cp1");
        let two = one.replace("[systems.cp1]", "[systems.cp2]");
        let err = only_machine(&[found(one, 1), found(two, 2)]).unwrap_err();
        assert!(err.contains("cp1, cp2; say which this machine is with `--name`"));
        assert!(only_machine(&[]).is_err());
    }

    #[test]
    fn finds_a_halt_beside_its_release() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("1.toml", "one"),
            ("2.toml", "two"),
            ("2.halt", "stop"),
            ("2.halt.sig", "sig"),
            ("3.halt", "no release"),
        ] {
            fs::write(dir.path().join(name), text).unwrap();
        }
        let found = found_in(dir.path()).unwrap();
        assert_eq!(found.len(), 2);
        let halt = found[0].halt.as_ref().unwrap();
        assert_eq!(
            (&halt.record[..], &halt.signatures[..]),
            (&b"stop"[..], "sig")
        );
        assert!(found[1].halt.is_none());
    }

    #[test]
    fn says_what_was_halted() {
        let decision = |halted: &[u64]| Decision {
            choice: Choice::Nothing,
            refused: Vec::new(),
            halted: halted
                .iter()
                .map(|serial| (*serial, "was halted by alice: it breaks".to_owned()))
                .collect(),
            ignored: Vec::new(),
        };
        let accepted = Accepted {
            serial: 2,
            issued: now(),
            ..Accepted::default()
        };
        let said = |halted: &[u64]| outcome(&decision(halted), Some(&accepted), 30);
        assert_eq!(
            said(&[]),
            (Kind::Done, "no newer release to take".to_owned())
        );
        assert_eq!(
            said(&[3]),
            (
                Kind::Done,
                "no newer release to take; release 3 was halted by alice: it breaks".to_owned()
            )
        );
        let (kind, message) = said(&[3, 2]);
        assert_eq!(kind, Kind::Held);
        assert!(message.starts_with("release 2, the last this machine took, was halted by alice"));
        let waits = Decision {
            choice: Choice::Wait("release 3 is early".to_owned()),
            ..decision(&[2])
        };
        let (kind, message) = outcome(&waits, Some(&accepted), 30);
        assert_eq!(kind, Kind::Held);
        assert!(message.ends_with("; release 3 is early"), "{message}");
        // One that never took any has nothing to stay on.
        assert_eq!(outcome(&decision(&[3]), None, 30).0, Kind::Held);
    }

    #[test]
    fn one_file_per_serial_and_none_too_big() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["3.toml", "03.toml", "+3.toml"] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        let big = vec![b'x'; MOST_BYTES as usize + 1];
        fs::write(dir.path().join("4.toml"), &big).unwrap();
        fs::write(dir.path().join("5.toml"), "five").unwrap();
        fs::write(dir.path().join("5.toml.sig"), &big).unwrap();
        let found = found_in(dir.path()).unwrap();
        let seen: Vec<_> = found.iter().map(|f| (f.serial, f.record.clone())).collect();
        assert_eq!(seen, [(5, b"five".to_vec()), (3, b"3.toml".to_vec())]);
        assert_eq!(found[0].signatures, "");
    }
}
