//! A home of one's own (0053): `home.toml`, evaluated by its owner, built into the store through
//! the machine's agent and switched by its owner, without sudo. Each generation is a store path
//! with links to the home's programs in `bin`, its files and units in `files`, and its model, in
//! `model.json`. `~/.local/state/wrath/home` links each one under `generations/`, and `current`
//! the one in use, which the home's files are linked through.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::{Map, Value, json};
use wrath_build::graph::{PackageRef, Packages};
use wrath_build::store::{Lab, StorePath};
use wrath_model::Model;

/// Where a home is when nothing says otherwise, in its owner's home.
pub const DEFAULT: &str = ".config/wrath";
/// Where a home's generations are, in its owner's home.
pub const STATE: &str = ".local/state/wrath/home";
/// The file a home starts from.
pub const HOME_FILE: &str = "home.toml";

/// The home of the user running the command: theirs at [`DEFAULT`], when they have one.
pub fn find() -> Option<PathBuf> {
    let dir = owner_home()?.join(DEFAULT);
    dir.join(HOME_FILE).is_file().then_some(dir)
}

fn owner_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn owner() -> Result<String, String> {
    std::env::var("USER").map_err(|_| "a home belongs to someone, and `USER` isn't set".to_owned())
}

/// Where the generations of the running user's home are.
fn state() -> Result<PathBuf, String> {
    owner_home()
        .map(|home| home.join(STATE))
        .ok_or_else(|| "a home is in someone's home directory, and `HOME` isn't set".to_owned())
}

/// The home's generations, by number, with the store path each one is.
fn generations(state: &Path) -> BTreeMap<u64, PathBuf> {
    let Ok(entries) = fs::read_dir(state.join("generations")) else {
        return BTreeMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let number = entry.file_name().to_str()?.parse().ok()?;
            Some((number, fs::read_link(entry.path()).ok()?))
        })
        .collect()
}

/// The generation in use, and the store path it is.
fn current(state: &Path) -> Option<(u64, PathBuf)> {
    let target = fs::read_link(state.join("current")).ok()?;
    let number = target.file_name()?.to_str()?.parse().ok()?;
    let path = fs::read_link(state.join("generations").join(target.file_name()?)).ok()?;
    Some((number, path))
}

const MODEL: &str = "model.json";

/// The model of the home a generation at `path` was built from.
fn model_at(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path.join(MODEL)).ok()?).ok()
}

/// `user`'s entry in the home model `model`, the one part of it a home makes.
fn entry<'a>(model: &'a Value, user: &str) -> &'a Value {
    &model["homes"][user]
}

/// The home a command runs for: its owner, where its generations are, and the model of the one
/// in use.
struct Here {
    user: String,
    state: PathBuf,
    before: Option<Value>,
}

impl Here {
    fn find() -> Result<Self, String> {
        let state = state()?;
        let before = current(&state).and_then(|(_, path)| model_at(&path));
        Ok(Here {
            user: owner()?,
            state,
            before,
        })
    }

    fn running(&self) -> Option<&Value> {
        self.before.as_ref().map(|model| entry(model, &self.user))
    }
}

fn to_value(model: &Model) -> Result<Value, String> {
    serde_json::from_str(&model.canonical()).map_err(|e| e.to_string())
}

/// Prints what applying `after` would change in the home, and says whether anything would.
fn show(here: &Here, after: &Value) -> bool {
    let changes = changes(here.running(), entry(after, &here.user));
    if changes.is_empty() && here.before.is_some() {
        println!("nothing to change");
        return false;
    }
    for line in &changes {
        println!("{line}");
    }
    true
}

/// What applying the home whose model is `model` would change.
pub fn plan(model: &Model) -> Result<ExitCode, String> {
    show(&Here::find()?, &to_value(model)?);
    Ok(ExitCode::SUCCESS)
}

/// Builds the home whose model is `model` and switches to it.
pub fn apply(model: &Model, yes: bool) -> Result<ExitCode, String> {
    let here = Here::find()?;
    let after = to_value(model)?;
    if !show(&here, &after) {
        return Ok(ExitCode::SUCCESS);
    }
    if !crate::generations::confirmed(yes, "switch to it?")? {
        return Ok(ExitCode::FAILURE);
    }
    let link = build(model, &after, &here.user, &here.state)?;
    let number = switch(&here.state, &link, &here.user, here.before.as_ref(), &after)?;
    println!("home generation {number} is current");
    Ok(ExitCode::SUCCESS)
}

/// Which home generation is in use, and what it has.
pub fn status() -> Result<ExitCode, String> {
    let here = Here::find()?;
    let Some((number, _)) = current(&here.state) else {
        println!("no home generation yet; `wrath apply` makes the first");
        return Ok(ExitCode::SUCCESS);
    };
    println!("home generation {number} is current");
    if let Some(home) = here.running() {
        println!("{}", summary(home));
    }
    Ok(ExitCode::SUCCESS)
}

/// The home's generations, oldest first, with the one in use marked.
pub fn history() -> Result<ExitCode, String> {
    let here = Here::find()?;
    let now = current(&here.state).map(|(number, _)| number);
    let all = generations(&here.state);
    if all.is_empty() {
        println!("no home generations yet");
    }
    for (number, path) in all {
        let mark = if Some(number) == now { "*" } else { " " };
        let what = model_at(&path).map_or_else(
            || "removed from the store".to_owned(),
            |model| summary(entry(&model, &here.user)),
        );
        println!("{mark} {number:>4}  {what}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Switches the home back to generation `to`, or the one before the one in use.
pub fn rollback(to: Option<u32>) -> Result<ExitCode, String> {
    let here = Here::find()?;
    let all = generations(&here.state);
    let now = current(&here.state).map(|(number, _)| number);
    let to = match to {
        Some(to) => u64::from(to),
        None => *all
            .keys()
            .rev()
            .find(|number| now.is_some_and(|now| **number < now))
            .ok_or("there's no home generation before this one to go back to")?,
    };
    let path = all
        .get(&to)
        .ok_or_else(|| format!("there's no home generation {to}; `wrath history` lists them"))?;
    let after =
        model_at(path).ok_or_else(|| format!("home generation {to} is no longer in the store"))?;
    let link = here.state.join("generations").join(to.to_string());
    switch(&here.state, &link, &here.user, here.before.as_ref(), &after)?;
    println!("home generation {to} is current");
    Ok(ExitCode::SUCCESS)
}

/// A home's packages and how many files and services it has, on a line.
fn summary(home: &Value) -> String {
    let packages = packages(home);
    let count = |section: &str| home[section].as_object().map_or(0, Map::len);
    format!(
        "packages: {}; {} files, {} services",
        if packages.is_empty() {
            "none".to_owned()
        } else {
            packages.join(", ")
        },
        count("files"),
        count("units"),
    )
}

/// What changes in a home going from `before` to `after`, the model's entries for it, as lines a
/// plan shows, with when each takes effect.
pub fn changes(before: Option<&Value>, after: &Value) -> Vec<String> {
    let empty = json!({});
    let before = before.unwrap_or(&empty);
    let mut lines = Vec::new();
    let (old, new) = (packages(before), packages(after));
    let mut packages = Vec::new();
    packages.extend(
        new.iter()
            .filter(|name| !old.contains(name))
            .map(|name| format!("  + {name} (tier: live)")),
    );
    packages.extend(
        old.iter()
            .filter(|name| !new.contains(name))
            .map(|name| format!("  - {name} (tier: live)")),
    );
    if !packages.is_empty() {
        lines.push("packages".to_owned());
        lines.extend(packages);
    }
    let none = Map::new();
    for (section, tier) in [("files", "live"), ("units", "restart")] {
        let old = before[section].as_object().unwrap_or(&none);
        let new = after[section].as_object().unwrap_or(&none);
        let mut changed = Vec::new();
        for (name, value) in new {
            match old.get(name) {
                None => changed.push(format!("  + {name} (tier: {tier})")),
                Some(was) if was != value => changed.push(format!("  ~ {name} (tier: {tier})")),
                Some(_) => {}
            }
        }
        changed.extend(
            old.keys()
                .filter(|name| !new.contains_key(*name))
                .map(|name| format!("  - {name} (tier: {tier})")),
        );
        if !changed.is_empty() {
            lines.push(
                if section == "units" {
                    "services"
                } else {
                    section
                }
                .to_owned(),
            );
            lines.extend(changed);
        }
    }
    lines
}

/// The packages a home's entry in the model names.
fn packages(home: &Value) -> Vec<String> {
    home["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Gets the home's packages, works out its tree and has it stored, as the next generation. The
/// generation's link is made first, so the agent keeps the tree from the start.
fn build(model: &Model, after: &Value, user: &str, state: &Path) -> Result<PathBuf, String> {
    let home = entry(after, user);
    let references = packages(home);
    let mut packages = Packages::new();
    if !references.is_empty() {
        let built = crate::run::built(model, &references, None)?;
        for (name, path) in references.iter().zip(built.paths) {
            packages.insert(
                name.clone(),
                PackageRef {
                    key: path.hash().to_owned(),
                    outputs: vec![path.clone()],
                    path,
                    indexes: Vec::new(),
                },
            );
        }
    }
    let work = crate::places::work();
    let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
    let (mut entries, mut objects) =
        wrath_build::graph::home_tree(&work, scratch.path(), user, home, &packages)?;
    let text = serde_json::to_string_pretty(after).map_err(|e| e.to_string())?;
    let object = wrath_build::graph::object_name(text.as_bytes());
    entries[MODEL] = json!({"kind": "file", "mode": 0o644, "object": object});
    objects.insert(object, json!(text));
    let number = generations(state).keys().max().map_or(1, |last| last + 1);
    let link = state.join("generations").join(number.to_string());
    let path = store(&work, &entries, &objects, &link)?;
    fs::create_dir_all(state.join("generations")).map_err(|e| at(state, e))?;
    let target = crate::places::in_store(&Lab::new(&work).on_host(&path));
    symlink(target, &link).map_err(|e| at(&link, e))?;
    Ok(link)
}

/// Stores the tree, through the agent when this user can't write the store.
fn store(
    work: &Path,
    entries: &Value,
    objects: &Map<String, Value>,
    keep: &Path,
) -> Result<StorePath, String> {
    if crate::generations::in_machine_store(work)
        && rustix::fs::access(work, rustix::fs::Access::WRITE_OK).is_err()
    {
        let socket = Path::new(crate::run::AGENT_SOCKET);
        return crate::agent::store_through(socket, "home", entries, objects, Some(keep));
    }
    wrath_build::graph::store_tree(work, "home", entries, objects)
}

/// Makes the generation at `link` current: its files linked into the home through `current`,
/// and the user's service manager told what changed. Returns its number.
fn switch(
    state: &Path,
    link: &Path,
    user: &str,
    before: Option<&Value>,
    after: &Value,
) -> Result<u64, String> {
    let number: u64 = link
        .file_name()
        .and_then(|name| name.to_str()?.parse().ok())
        .ok_or_else(|| format!("{} isn't a generation", link.display()))?;
    let current = state.join("current");
    let partial = state.join(".current.new");
    let _ = fs::remove_file(&partial);
    symlink(Path::new("generations").join(number.to_string()), &partial)
        .and_then(|()| fs::rename(&partial, &current))
        .map_err(|e| at(&current, e))?;
    let source = fs::read_link(link).map_err(|e| at(link, e))?.join("files");
    let through = current.join("files");
    let home = owner_home().ok_or("`HOME` isn't set")?;
    let files = crate::homes::Files {
        user,
        home: &home,
        owner: None,
        source: &source,
        through: &through,
    };
    for note in crate::homes::link(Path::new("/"), &files, &state.join("linked"))? {
        crate::style::note(&note);
    }
    services(before.map(|model| entry(model, user)), entry(after, user));
    Ok(number)
}

/// Tells the user's service manager about the home's units: it reloads them, stops those gone,
/// restarts those changed that run, and starts those added that a target it's reached wants.
/// Without a service manager, as over ssh without a session, it's said and left for the next
/// login.
fn services(before: Option<&Value>, after: &Value) {
    let none = Map::new();
    let old = before
        .and_then(|home| home["units"].as_object())
        .unwrap_or(&none);
    let new = after["units"].as_object().unwrap_or(&none);
    if old.is_empty() && new.is_empty() {
        return;
    }
    let systemctl = |args: &[&str]| {
        Command::new("systemctl")
            .arg("--user")
            .args(args)
            .output()
            .is_ok_and(|out| out.status.success())
    };
    if !systemctl(&["daemon-reload"]) {
        crate::style::note(
            "your service manager isn't running here; the home's services start at your next login",
        );
        return;
    }
    for name in old.keys().filter(|name| !new.contains_key(*name)) {
        if !systemctl(&["stop", name]) {
            crate::style::warning(&format!("couldn't stop {name}"));
        }
    }
    for (name, unit) in new {
        match old.get(name) {
            Some(was) if was == unit => {}
            Some(_) => {
                if !systemctl(&["try-restart", name]) {
                    crate::style::warning(&format!("couldn't restart {name}"));
                }
            }
            None => {
                if !systemctl(&["start", "--no-block", name]) {
                    crate::style::warning(&format!("couldn't start {name}"));
                }
            }
        }
    }
}

fn at(path: &Path, e: std::io::Error) -> String {
    format!("{}: {e}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_says_what_changes_in_the_home_and_when() {
        let before = json!({
            "packages": ["jq", "ripgrep"],
            "files": {"~/.gitconfig": {"text": "a"}, "~/.old": {"text": "x"}},
            "units": {"syncthing.service": {"sections": []}},
        });
        let after = json!({
            "packages": ["jq", "helix"],
            "files": {"~/.gitconfig": {"text": "b"}, "~/.new": {"text": "y"}},
            "units": {},
        });
        assert_eq!(
            changes(Some(&before), &after),
            [
                "packages",
                "  + helix (tier: live)",
                "  - ripgrep (tier: live)",
                "files",
                "  ~ ~/.gitconfig (tier: live)",
                "  + ~/.new (tier: live)",
                "  - ~/.old (tier: live)",
                "services",
                "  - syncthing.service (tier: restart)",
            ]
        );
        assert!(changes(Some(&after), &after).is_empty());
        assert_eq!(
            changes(None, &json!({"packages": ["jq"]})),
            ["packages", "  + jq (tier: live)"]
        );
    }

    #[test]
    fn generations_are_read_from_their_links() {
        let state = tempfile::tempdir().unwrap();
        let generations_dir = state.path().join("generations");
        fs::create_dir_all(&generations_dir).unwrap();
        symlink("/wrath/store/a-home", generations_dir.join("1")).unwrap();
        symlink("/wrath/store/b-home", generations_dir.join("2")).unwrap();
        symlink("generations/2", state.path().join("current")).unwrap();
        assert_eq!(
            generations(state.path())
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(
            current(state.path()),
            Some((2, PathBuf::from("/wrath/store/b-home")))
        );
    }
}
