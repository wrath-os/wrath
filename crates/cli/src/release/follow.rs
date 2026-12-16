//! Following releases on a machine whose configuration lists `updates.signed_by`: which release
//! to apply, its configuration fetched and checked, and what's kept once it's applied.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use wrath_build::whole;
use wrath_eval::Value;
use wrath_model::Model;

use super::accept::{self, Accepted, Choice, Found, Rules};
use super::record::Release;
use super::signature::Key;
use crate::config_from::{self, ConfigFrom};
use crate::trees::{self, Origin};
use crate::upgrade::{self, Kind};

/// What the machine has accepted, kept outside generations.
const ACCEPTED: &str = "wrath/system/release.json";
/// Records refused because another one was accepted under the same serial.
const EVIDENCE: &str = "wrath/system/release-evidence";
/// The branch of the followed repository releases are kept on, unless `updates.releases` says.
const BRANCH: &str = "wrath-releases";

/// The release this command applies, once it's chosen.
static CHOSEN: OnceLock<Chosen> = OnceLock::new();
/// The keys the release's configuration lists, once it's evaluated.
static LISTED: OnceLock<Vec<String>> = OnceLock::new();

struct Chosen {
    release: Release,
    hash: String,
    /// The system it pins for this machine.
    system: String,
    /// The keys the running configuration lists, to see which the release retires.
    signed_by: Vec<String>,
}

/// What a machine needs to follow releases, from its running configuration.
pub(crate) struct Settings {
    pub signed_by: Vec<String>,
    pub signatures: usize,
    releases: Option<String>,
    warn_days: i64,
}

impl Settings {
    pub(crate) fn of(model: &Model) -> Option<Settings> {
        let signed_by: Vec<String> = match model.options.get("updates.signed_by")? {
            Value::List(keys) => keys
                .iter()
                .filter_map(|key| match key {
                    Value::Str(key) => Some(key.clone()),
                    _ => None,
                })
                .collect(),
            _ => return None,
        };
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
        Some(Settings {
            signed_by,
            signatures: usize::try_from(int("updates.signatures", 1)).unwrap_or(1),
            releases,
            warn_days: int("updates.release_warn", 30),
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

/// Whether the running configuration follows releases.
pub(crate) fn follows_releases(model: &Model) -> bool {
    Settings::of(model).is_some()
}

/// Chooses the release a machine following `from` with `model` running applies, and fetches its
/// configuration. An automatic upgrade with nothing to apply keeps why and stops; anything else
/// acts on the release the machine took last when nothing newer passes.
pub(crate) fn resolve(model: &Model, from: &str, automatic: bool) -> Result<Next, String> {
    let settings = Settings::of(model).ok_or("this machine follows no releases")?;
    let root = Path::new("/");
    let (repository, _) = config_from::split_dir(from);
    let given = crate::machine::Given::read(Path::new(crate::machine::MACHINE_FILE))?;
    let name = crate::machine::name(&given).ok_or("this machine has no name to find it by")?;
    let found = found(&releases_url(repository, settings.releases.as_deref())?)?;
    let accepted = read_accepted(root);
    let rules = Rules {
        name: &name,
        repository,
        signed_by: &settings.signed_by,
        signatures: settings.signatures,
    };
    let decision = accept::choose(&found, accepted.as_ref(), &rules, now())?;
    for (serial, why) in &decision.refused {
        crate::style::warning(&format!("release {serial} {why}"));
        if why.contains("signed two releases") {
            keep_evidence(root, *serial, &found);
        }
    }
    let (release, hash) = match decision.choice {
        Choice::Take { release, hash } => (release, hash),
        choice if automatic => {
            return Ok(Next::Done(stop(root, choice, &found, settings.warn_days)));
        }
        choice => {
            let accepted = accepted.ok_or_else(|| match &choice {
                Choice::Wait(why) => format!("no release to act on yet: {why}"),
                _ => "no release this machine takes has been found".to_owned(),
            })?;
            let taken = found
                .iter()
                .find(|f| f.serial == accepted.serial && accept::hash(&f.record) == accepted.hash)
                .ok_or_else(|| format!("release {} isn't there any more", accepted.serial))?;
            let text = String::from_utf8_lossy(&taken.record);
            (Release::parse(&text)?, accepted.hash.clone())
        }
    };
    let pinned = release.systems[&name].clone();
    println!(
        "release {}, commit {}",
        release.serial,
        short(&release.commit)
    );
    let config = configuration(&release, &pinned.configuration)?;
    config_from::set(ConfigFrom::Url {
        url: from.to_owned(),
        rev: Some(release.commit.clone()),
        date: None,
    });
    let _ = CHOSEN.set(Chosen {
        release,
        hash,
        system: pinned.system,
        signed_by: settings.signed_by,
    });
    Ok(Next::Config(config))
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
        chosen.release.serial,
        chosen.system,
        system.display()
    ))
}

/// Keeps the chosen release as accepted, once applying it is done, with the keys it retires:
/// those the running configuration lists and the release's doesn't.
pub(crate) fn accepted() -> Result<(), String> {
    let (Some(chosen), Some(listed)) = (CHOSEN.get(), LISTED.get()) else {
        return Ok(());
    };
    let root = Path::new("/");
    let mut retired = read_accepted(root).map(|a| a.retired).unwrap_or_default();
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
        serial: chosen.release.serial,
        issued: chosen.release.issued,
        hash: chosen.hash.clone(),
        retired,
    };
    let path = root.join(ACCEPTED);
    let text = serde_json::to_string_pretty(&accepted).map_err(|e| e.to_string())?;
    whole::write(&path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))
}

/// What `upgrade::finish` says of an upgrade to the chosen release, when there is one.
pub(crate) fn done_message() -> Option<String> {
    let chosen = CHOSEN.get()?;
    Some(format!(
        "up to date with release {}, commit {}",
        chosen.release.serial,
        short(&chosen.release.commit)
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

/// The releases kept at `url`: each `SERIAL.toml`, with `SERIAL.toml.sig` beside it.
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
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let file = entry.file_name();
        let Some(serial) = file
            .to_str()
            .and_then(|name| name.strip_suffix(".toml"))
            .and_then(|serial| serial.parse::<u64>().ok())
        else {
            continue;
        };
        let record = fs::read(entry.path()).map_err(|e| e.to_string())?;
        let signatures =
            fs::read_to_string(dir.join(format!("{serial}.toml.sig"))).unwrap_or_default();
        found.push(Found {
            serial,
            record,
            signatures,
        });
    }
    Ok(found)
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

/// Keeps why an automatic upgrade took no release, and warns when releases stopped coming.
fn stop(root: &Path, choice: Choice, found: &[Found], warn_days: i64) -> ExitCode {
    let (kind, message) = match choice {
        Choice::Wait(why) => (Kind::Waiting, why),
        _ => match days_since_newest(found) {
            None => (
                Kind::Held,
                "no releases found where they're kept".to_owned(),
            ),
            Some(days) if days > warn_days => (
                Kind::Held,
                format!(
                    "no new release for {days} days: where releases are kept may be holding them \
                     back"
                ),
            ),
            Some(_) => (Kind::Done, "no newer release".to_owned()),
        },
    };
    println!("{message}");
    if let Err(e) = upgrade::keep(root, kind, &message) {
        crate::style::warning(&e);
    }
    ExitCode::SUCCESS
}

fn days_since_newest(found: &[Found]) -> Option<i64> {
    let newest = found
        .iter()
        .filter_map(|f| Release::parse(&String::from_utf8_lossy(&f.record)).ok())
        .map(|release| release.issued)
        .max()?;
    Some((now() - newest) / 86_400)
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

fn read_accepted(root: &Path) -> Option<Accepted> {
    let text = fs::read_to_string(root.join(ACCEPTED)).ok()?;
    serde_json::from_str(&text).ok()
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
}
