//! A home of one's own (0053): `home.toml`, evaluated by its owner, built into the store through
//! the machine's agent and switched by its owner, without sudo. Each generation is a store path
//! with links to the home's programs in `bin`, its files and units in `files`, and its model, in
//! `model.json`. `~/.local/state/wrath/home` links each one under `generations/`, and `current`
//! the one in use, which the home's files are linked through.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::{Map, Value, json};
use wrath_build::graph::{PackageRef, Packages};
use wrath_build::store::{Lab, StorePath};
use wrath_build::whole;
use wrath_eval::DeclaredSource;
use wrath_model::{Model, Source};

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
    /// The sources the home at its configuration takes from the system, at the system's version.
    followed: BTreeMap<String, Source>,
}

impl Here {
    fn find(config: &Path) -> Result<Self, String> {
        let state = state()?;
        let before = current(&state).and_then(|(_, path)| model_at(&path));
        Ok(Here {
            user: owner()?,
            state,
            before,
            followed: followed_here(config),
        })
    }

    fn running(&self) -> Option<&Value> {
        self.before.as_ref().map(|model| entry(model, &self.user))
    }
}

/// The whole model, which the home's tree is built from.
fn to_value(model: &Model) -> Result<Value, String> {
    serde_json::from_str(&model.canonical()).map_err(|e| e.to_string())
}

/// The model with what only its owner may read hidden, as the generation keeps it where anyone
/// can read it, and as plans compare it with the one before.
fn shown_value(model: &Model) -> Result<Value, String> {
    serde_json::from_str(&model.shown()).map_err(|e| e.to_string())
}

/// Prints what applying `after` would change in the home, and says whether anything would.
fn show(here: &Here, model: &Model, after: &Value) -> Result<bool, String> {
    let system =
        crate::activate::files_in(&crate::homes::through_running(&here.user)).unwrap_or_default();
    if let Some(both) = clashes(&system, entry(after, &here.user)).first() {
        return Err(format!(
            "`~/{both}` is written by this home and by the system's `[users.{}]`; take it out \
             of one of them",
            here.user
        ));
    }
    let mut changes = source_changes(here.before.as_ref(), after, &here.followed);
    let secrets = |model: Option<&Value>| {
        model
            .and_then(|m| m["secrets"].as_object().cloned())
            .unwrap_or_default()
    };
    changes.extend(section(
        "secrets",
        &secrets(here.before.as_ref()),
        &secrets(Some(after)),
        "live",
        &BTreeMap::new(),
    ));
    let notes = reload_notes(model, &here.user);
    changes.extend(self::changes(
        here.running(),
        entry(after, &here.user),
        &notes,
    ));
    if changes.is_empty() && here.before.is_some() {
        println!("nothing to change");
        return Ok(false);
    }
    for line in &changes {
        println!("{line}");
    }
    Ok(true)
}

/// The paths in the home, as `.config/git/config`, that both `home` and the system write, the
/// system's being `system`.
fn clashes(system: &BTreeSet<PathBuf>, home: &Value) -> Vec<String> {
    let files = home["files"].as_object().into_iter().flatten();
    let templates = home["templates"].as_object().into_iter().flatten();
    let files = files
        .chain(templates)
        .filter_map(|(path, _)| path.strip_prefix("~/").map(str::to_owned));
    let units = home["units"].as_object().into_iter().flatten();
    let units = units.map(|(name, _)| format!(".config/systemd/user/{name}"));
    files
        .chain(units)
        .filter(|path| system.contains(Path::new(path)))
        .collect()
}

/// What applying the home whose model is `model` would change.
pub fn plan(config: &Path, model: &Model) -> Result<ExitCode, String> {
    show(&Here::find(config)?, model, &shown_value(model)?)?;
    Ok(ExitCode::SUCCESS)
}

/// Builds the home whose model is `model` and switches to it.
pub fn apply(config: &Path, model: &Model, yes: bool) -> Result<ExitCode, String> {
    // The lock pins what the generation is built from, as a system's does.
    let model = &crate::generations::locked(config, model.clone())?;
    let here = Here::find(config)?;
    let after = shown_value(model)?;
    if !show(&here, model, &after)? {
        return Ok(ExitCode::SUCCESS);
    }
    if !crate::generations::confirmed(yes, "switch to it?")? {
        return Ok(ExitCode::FAILURE);
    }
    let number = make_current(config, &here, model, &after)?;
    println!("home generation {number} is current");
    Ok(ExitCode::SUCCESS)
}

/// Builds the next generation of the home from `model`, shown as `after`, and switches to it.
/// Returns its number.
fn make_current(config: &Path, here: &Here, model: &Model, after: &Value) -> Result<u64, String> {
    let link = build(
        config,
        model,
        &to_value(model)?,
        after,
        &here.user,
        &here.state,
    )?;
    switch(&here.state, &link, &here.user, here.before.as_ref(), after)
}

/// `apply --watch` for a home: applies each save of `config`, evaluated by `evaluate`, by itself
/// when it only changes files and after asking otherwise, until Ctrl-C. Stopping asks whether to
/// keep what runs, or else switches back to the generation in use when watching began; the
/// generations made on the way are let go either way.
pub fn watch(
    config: &Path,
    watched: &[PathBuf],
    evaluate: impl Fn() -> Option<Model>,
) -> Result<ExitCode, String> {
    let state = state()?;
    let began = current(&state).map(|(number, _)| number);
    let mut made = Vec::new();
    println!(
        "watching {}: a save that only changes files is applied at once, anything more asks \
         first; Ctrl-C stops",
        config.display()
    );
    let save = || match evaluate().map(|model| offer(config, model)) {
        Some(Ok(number)) => made.extend(number),
        Some(Err(message)) => {
            crate::style::error(&message);
            println!("waiting for the next save");
        }
        None => println!("waiting for the next save"),
    };
    crate::watch::saves(watched, save, || {})?;
    println!();
    let Some(&last) = made.last() else {
        println!("stopped watching");
        return Ok(ExitCode::SUCCESS);
    };
    let kept = match began {
        None => {
            println!("it's the home's first generation, so it stays");
            Some(last)
        }
        Some(began) => {
            if crate::generations::confirmed(false, "keep what runs as a generation?")? {
                Some(last)
            } else {
                switch_to(config, began)?;
                None
            }
        }
    };
    for number in made.iter().filter(|number| Some(**number) != kept) {
        let link = state.join("generations").join(number.to_string());
        if let Err(e) = fs::remove_file(&link) {
            crate::style::warning(&at(&link, e));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Applies one save of a watched home, shown as a plan, by itself when it only changes files and
/// otherwise after asking. Returns the generation it made, if it made one.
fn offer(config: &Path, model: Model) -> Result<Option<u64>, String> {
    let model = &crate::generations::locked(config, model)?;
    let here = Here::find(config)?;
    let after = shown_value(model)?;
    if !show(&here, model, &after)? {
        return Ok(None);
    }
    let by_itself = here
        .before
        .as_ref()
        .is_some_and(|before| only_files(before, &after, &here.user));
    if !by_itself && !crate::generations::confirmed(false, "more than files changed; apply it?")? {
        println!("not applied");
        return Ok(None);
    }
    let number = make_current(config, &here, model, &after)?;
    println!("applied as home generation {number}");
    Ok(Some(number))
}

/// Whether going from the home model `before` to `after` changes nothing but `user`'s files and
/// how programs read them again, which a watch applies without asking. The options a save
/// changes are left out, since anything they do shows elsewhere in the model.
fn only_files(before: &Value, after: &Value, user: &str) -> bool {
    let rest = |model: &Value| {
        let mut model = model.clone();
        if let Some(home) = model
            .get_mut("homes")
            .and_then(|homes| homes.get_mut(user))
            .and_then(Value::as_object_mut)
        {
            home.remove("files");
            home.remove("templates");
        }
        if let Some(fields) = model.as_object_mut() {
            for field in ["options", "reloads", "setting_files", "overridden"] {
                fields.remove(field);
            }
        }
        model
    };
    rest(before) == rest(after)
}

/// Which home generation is in use, and what it has.
pub fn status(config: &Path) -> Result<ExitCode, String> {
    let here = Here::find(config)?;
    let Some((number, _)) = current(&here.state) else {
        println!("no home generation yet; `wrath apply` makes the first");
        return Ok(ExitCode::SUCCESS);
    };
    println!("home generation {number} is current");
    if let Some(home) = here.running() {
        println!("{}", summary(home));
    }
    for line in behind(here.before.as_ref(), &here.followed) {
        println!("{line}");
    }
    Ok(ExitCode::SUCCESS)
}

/// The home's generations, oldest first, with the one in use marked.
pub fn history(config: &Path) -> Result<ExitCode, String> {
    let here = Here::find(config)?;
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
pub fn rollback(config: &Path, to: Option<u32>) -> Result<ExitCode, String> {
    let to = match to {
        Some(to) => u64::from(to),
        None => {
            let state = state()?;
            let now = current(&state).map(|(number, _)| number);
            *generations(&state)
                .keys()
                .rev()
                .find(|number| now.is_some_and(|now| **number < now))
                .ok_or("there's no home generation before this one to go back to")?
        }
    };
    switch_to(config, to)?;
    Ok(ExitCode::SUCCESS)
}

/// Switches the home to its generation `to`.
fn switch_to(config: &Path, to: u64) -> Result<(), String> {
    let here = Here::find(config)?;
    let path = generations(&here.state)
        .remove(&to)
        .ok_or_else(|| format!("there's no home generation {to}; `wrath history` lists them"))?;
    let after =
        model_at(&path).ok_or_else(|| format!("home generation {to} is no longer in the store"))?;
    let link = here.state.join("generations").join(to.to_string());
    switch(&here.state, &link, &here.user, here.before.as_ref(), &after)?;
    println!("home generation {to} is current");
    Ok(())
}

/// How the sources a home is built from move between the model `before` and the one `after`, as
/// lines a plan shows: `grapes 1d06008 -> 3a9f2c1, with the system` for one it follows.
fn source_changes(
    before: Option<&Value>,
    after: &Value,
    followed: &BTreeMap<String, Source>,
) -> Vec<String> {
    let empty = Map::new();
    let old = before
        .and_then(|m| m["sources"].as_object())
        .unwrap_or(&empty);
    let new = after["sources"].as_object().unwrap_or(&empty);
    let with = |name: &str| {
        if followed.contains_key(name) {
            ", with the system"
        } else {
            ""
        }
    };
    let mut lines: Vec<String> = new
        .iter()
        .filter_map(|(name, source)| match old.get(name) {
            Some(was) if was["hash"] == source["hash"] => None,
            Some(was) => Some(format!(
                "  {name} {} -> {}{}",
                shown(was),
                shown(source),
                with(name)
            )),
            None if before.is_some() => Some(format!("  + {name} {}{}", shown(source), with(name))),
            None => None,
        })
        .collect();
    if !lines.is_empty() {
        lines.insert(0, "sources".to_owned());
    }
    lines
}

/// What `status` says about each source the home follows that the system has moved since the
/// home's generation in use was built.
fn behind(before: Option<&Value>, followed: &BTreeMap<String, Source>) -> Vec<String> {
    let Some(before) = before else {
        return Vec::new();
    };
    followed
        .iter()
        .filter_map(|(name, source)| {
            let was = &before["sources"][name.as_str()];
            if was["hash"] == source.hash.as_str() {
                return None;
            }
            let now = json!({"rev": source.rev, "hash": source.hash});
            Some(format!(
                "the system has {name} {}, and this home {}; `wrath apply` moves it with the \
                 system",
                shown(&now),
                shown(was),
            ))
        })
        .collect()
}

/// A source's version, as its commit or else its hash, shortened.
fn shown(source: &Value) -> String {
    let version = source["rev"]
        .as_str()
        .or(source["hash"].as_str())
        .unwrap_or("");
    if version.is_empty() {
        "unpinned".to_owned()
    } else {
        version.chars().take(12).collect()
    }
}

/// Decrypts the secrets of the home generation in use, as its unit does at login.
pub fn unlock_current() -> Result<ExitCode, String> {
    let (user, state) = (owner()?, state()?);
    let (_, generation) = current(&state).ok_or("there's no home generation in use")?;
    let home = owner_home().ok_or("`HOME` isn't set")?;
    for note in crate::home_secrets::unlock(&state, &generation, &user, &home)? {
        crate::style::note(&note);
    }
    Ok(ExitCode::SUCCESS)
}

/// The home's key on this machine, which its `secret_recipients` encrypt its secrets to.
pub fn recipients() -> Result<ExitCode, String> {
    println!("{}", crate::home_secrets::recipient(&state()?)?);
    Ok(ExitCode::SUCCESS)
}

/// Where the home's key is, for `wrath secret edit`, once it has one.
pub fn key_file() -> Option<PathBuf> {
    crate::home_secrets::identity_file(&state().ok()?)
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

/// What a plan notes under each of `user`'s files in `model`, by path as `~/.config/mako/config`:
/// how a program already running reads it again.
fn reload_notes(model: &Model, user: &str) -> BTreeMap<String, String> {
    let prefix = format!("~{user}/");
    let in_home = |path: &str| path.strip_prefix(&prefix).map(|rest| format!("~/{rest}"));
    let reloads = model
        .reloads
        .iter()
        .filter_map(|(path, reload)| Some((in_home(path)?, reload.describe())));
    let settings = model
        .setting_files
        .iter()
        .filter_map(|path| Some((in_home(path)?, wrath_eval::READ_AT_START.to_owned())));
    // A file with a reload says how; any other setting is read when its program starts.
    let mut notes: BTreeMap<String, String> = settings.collect();
    notes.extend(reloads);
    notes
}

/// What changes in a home going from `before` to `after`, the model's entries for it, as lines a
/// plan shows, with when each takes effect.
pub fn changes(
    before: Option<&Value>,
    after: &Value,
    notes: &BTreeMap<String, String>,
) -> Vec<String> {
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
    // A file filled in with secrets is a file like any other, to whoever reads the plan.
    let files = |home: &Value| {
        let mut files = home["files"].as_object().cloned().unwrap_or_default();
        files.extend(home["templates"].as_object().cloned().unwrap_or_default());
        files
    };
    let units = |home: &Value| home["units"].as_object().cloned().unwrap_or_default();
    lines.extend(section(
        "files",
        &files(before),
        &files(after),
        "live",
        notes,
    ));
    lines.extend(section(
        "services",
        &units(before),
        &units(after),
        "restart",
        &BTreeMap::new(),
    ));
    lines
}

/// The lines a plan shows under `header` for what's added, changed and gone between `old` and
/// `new`, each taking effect as `tier` says, and a changed one followed by its note in `notes`.
fn section(
    header: &str,
    old: &Map<String, Value>,
    new: &Map<String, Value>,
    tier: &str,
    notes: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut lines: Vec<String> = new
        .iter()
        .flat_map(|(name, value)| match old.get(name) {
            None => vec![format!("  + {name} (tier: {tier})")],
            Some(was) if was != value => {
                let note = notes.get(name).map(|note| format!("      {note}"));
                [format!("  ~ {name} (tier: {tier})")]
                    .into_iter()
                    .chain(note)
                    .collect()
            }
            Some(_) => Vec::new(),
        })
        .collect();
    lines.extend(
        old.keys()
            .filter(|name| !new.contains_key(*name))
            .map(|name| format!("  - {name} (tier: {tier})")),
    );
    if !lines.is_empty() {
        lines.insert(0, header.to_owned());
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
/// generation's link is made first, so the agent keeps the tree from the start. It keeps
/// `shown` as its model.
fn build(
    config: &Path,
    model: &Model,
    after: &Value,
    shown: &Value,
    user: &str,
    state: &Path,
) -> Result<PathBuf, String> {
    let home = entry(after, user);
    let references = packages(home);
    let mut packages = Packages::new();
    if !references.is_empty() {
        let asked = asked_for(config, model, &references)?;
        let built = crate::run::built(model, &asked, None)?;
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
    let text = serde_json::to_string_pretty(shown).map_err(|e| e.to_string())?;
    let object = wrath_build::graph::object_name(text.as_bytes());
    entries[MODEL] = json!({"kind": "file", "mode": 0o644, "object": object});
    objects.insert(object, json!(text));
    let wrath = std::env::current_exe().map_err(|e| format!("where wrath is: {e}"))?;
    crate::home_secrets::add(
        model,
        after,
        user,
        state,
        &wrath,
        &mut entries,
        &mut objects,
    )?;
    let number = generations(state).keys().max().map_or(1, |last| last + 1);
    let link = state.join("generations").join(number.to_string());
    let path = store(&work, &entries, &objects, &link)?;
    fs::create_dir_all(state.join("generations")).map_err(|e| at(state, e))?;
    let target = crate::places::in_store(&Lab::new(&work).on_host(&path));
    symlink(target, &link).map_err(|e| at(&link, e))?;
    Ok(link)
}

/// What to build `references` as. The agent builds bare names from the system's grapes, so a
/// home that keeps grapes at its own version asks for each by that version's URL instead: one
/// that says `follow_system = false`, whose grapes is elsewhere than the system's, or on a
/// machine without a wrath system.
fn asked_for(config: &Path, model: &Model, references: &[String]) -> Result<Vec<String>, String> {
    let grapes = crate::places::GRAPES_SOURCE;
    let declared = wrath_eval::declared_sources(&wrath_eval::DirFs::new(config), None);
    let kept_apart = declared
        .get(grapes)
        .is_some_and(|source| !source.follow_system);
    // Without a wrath system, the agent has no grapes of its own.
    let own = match crate::places::running_sources() {
        None => true,
        Some(system) => {
            kept_apart
                || system.contains_key(grapes) && !followed(&declared, &system).contains_key(grapes)
        }
    };
    if !crate::run::through_agent() || crate::places::given() || !own {
        return Ok(references.to_vec());
    }
    let pin = model.sources.get(grapes);
    let at = pin
        .and_then(|pin| Some((pin.url.as_str(), pin.rev.as_deref()?)))
        .filter(|(url, _)| url.starts_with("github:"));
    let Some((url, rev)) = at else {
        return Err(
            "your home keeps grapes at its own version, which the machine's agent builds from \
             a `github:` URL at the commit the home's lock pins; `wrath update` pins it"
                .to_owned(),
        );
    };
    Ok(crate::run::pinned_references(url, rev, references))
}

/// Stores the tree, through the agent when this user can't write the store.
fn store(
    work: &Path,
    entries: &Value,
    objects: &Map<String, Value>,
    keep: &Path,
) -> Result<StorePath, String> {
    if crate::run::through_agent() {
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
    whole::link(&Path::new("generations").join(number.to_string()), &current)
        .map_err(|e| at(&current, e))?;
    let generation = fs::read_link(link).map_err(|e| at(link, e))?;
    let source = generation.join("files");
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
    match crate::home_secrets::unlock(state, &generation, user, &home) {
        Ok(notes) => notes.iter().for_each(|note| crate::style::note(note)),
        Err(e) => crate::style::warning(&e),
    }
    services(before.map(|model| entry(model, user)), entry(after, user));
    tell_programs(before, after, user, &home);
    Ok(number)
}

/// Says which changed files in the home have files their programs keep of their own going over
/// them, and tells programs running in the session about the files that changed, as each says
/// it reads them again. Models that don't read back, as from an older wrath, tell nothing.
fn tell_programs(before: Option<&Value>, after: &Value, user: &str, home: &Path) {
    let read = |model: &Value| Model::from_json(&model.to_string()).ok();
    let (Some(before), Some(after)) = (before.and_then(read), read(after)) else {
        return;
    };
    for note in crate::reload::overridden(&before, &after, user, home) {
        crate::style::note(&note);
    }
    let due = crate::reload::due(&before, &after, user);
    let uid = rustix::process::getuid().as_raw();
    for failed in crate::reload::tell(user, uid, &due, false) {
        crate::style::warning(&failed);
    }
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

/// The sources a home takes from the system it runs on: grapes, and each other source it
/// declares, that the system has at the same URL, unless the home says `follow_system = false`.
/// Each is at the system's version.
pub fn followed(
    declared: &BTreeMap<String, DeclaredSource>,
    system: &BTreeMap<String, Source>,
) -> BTreeMap<String, Source> {
    let grapes = crate::places::GRAPES_SOURCE;
    let names = declared
        .keys()
        .map(String::as_str)
        .chain((!declared.contains_key(grapes)).then_some(grapes));
    names
        .filter_map(|name| {
            let (url, follows) = declared
                .get(name)
                .map_or((crate::places::GRAPES_URL, true), |d| {
                    (d.url.as_str(), d.follow_system)
                });
            let source = system
                .get(name)
                .filter(|source| follows && source.url == url)?;
            Some((name.to_owned(), source.clone()))
        })
        .collect()
}

/// [`followed`] for the configuration at `config`, when it's a home on a machine that runs a
/// wrath system.
pub fn followed_here(config: &Path) -> BTreeMap<String, Source> {
    if !crate::is_home(config) {
        return BTreeMap::new();
    }
    let Some(system) = crate::places::running_sources() else {
        return BTreeMap::new();
    };
    followed(
        &wrath_eval::declared_sources(&wrath_eval::DirFs::new(config), None),
        &system,
    )
}

fn at(path: &Path, e: std::io::Error) -> String {
    format!("{}: {e}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_that_only_changes_files_applies_by_itself() {
        let model = |files: Value, packages: Value, secrets: Value| {
            json!({
                "homes": {"john": {"packages": packages, "files": files}},
                "secrets": secrets,
                "reloads": {"~john/.config/a": "watched"},
                "options": {"files": files},
            })
        };
        let before = model(json!({"~/.a": "1"}), json!(["jq"]), json!({}));
        let files = json!({"~/.a": "2", "~/.b": "3"});
        let mut after = model(files.clone(), json!(["jq"]), json!({}));
        after["reloads"] = json!({});
        assert!(only_files(&before, &after, "john"));
        let packages = model(files.clone(), json!(["jq", "helix"]), json!({}));
        assert!(!only_files(&before, &packages, "john"));
        let secrets = model(files, json!(["jq"]), json!({"token": {}}));
        assert!(!only_files(&before, &secrets, "john"));
    }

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
        let notes = BTreeMap::from([(
            "~/.gitconfig".to_owned(),
            "read again on its own".to_owned(),
        )]);
        assert_eq!(
            changes(Some(&before), &after, &notes),
            [
                "packages",
                "  + helix (tier: live)",
                "  - ripgrep (tier: live)",
                "files",
                "  ~ ~/.gitconfig (tier: live)",
                "      read again on its own",
                "  + ~/.new (tier: live)",
                "  - ~/.old (tier: live)",
                "services",
                "  - syncthing.service (tier: restart)",
            ]
        );
        assert!(changes(Some(&after), &after, &notes).is_empty());
        assert_eq!(
            changes(None, &json!({"packages": ["jq"]}), &notes),
            ["packages", "  + jq (tier: live)"]
        );
    }

    #[test]
    fn a_home_plan_says_how_running_programs_read_changed_settings() {
        let mut model = Model::default();
        for path in ["mako/config", "bat/config", "git/config"] {
            model.homes.entry("john".into()).or_default().files.insert(
                format!("~/.config/{path}"),
                wrath_model::File {
                    text: String::new(),
                    mode: 0o644,
                },
            );
        }
        model
            .setting_files
            .insert("~john/.config/mako/config".into());
        model
            .setting_files
            .insert("~john/.config/bat/config".into());
        model.reloads.insert(
            "~john/.config/mako/config".into(),
            wrath_eval::Reload::Command(vec!["makoctl".into(), "reload".into()]),
        );

        assert_eq!(
            reload_notes(&model, "john"),
            BTreeMap::from([
                (
                    "~/.config/bat/config".to_owned(),
                    "running programs read it again when they start".to_owned()
                ),
                (
                    "~/.config/mako/config".to_owned(),
                    "read again with `makoctl reload`".to_owned()
                ),
            ])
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

    fn source(url: &str, rev: &str) -> Source {
        Source {
            url: url.to_owned(),
            rev: Some(rev.to_owned()),
            hash: format!("{rev}-hash"),
            date: None,
        }
    }

    fn declared(url: &str, follow_system: bool) -> DeclaredSource {
        let mut sources = wrath_eval::Sources::default();
        let file = sources.add("home.toml".to_owned(), String::new());
        DeclaredSource {
            url: url.to_owned(),
            at: wrath_eval::Span::new(file, 0..0),
            follow_system,
        }
    }

    #[test]
    fn a_home_follows_grapes_and_the_sources_it_shares_with_the_system() {
        let system = BTreeMap::from([
            (
                "grapes".to_owned(),
                source(crate::places::GRAPES_URL, "3a9f2c1"),
            ),
            ("acme".to_owned(), source("github:acme/set", "aaa")),
            ("other".to_owned(), source("github:other/set", "bbb")),
            ("moved".to_owned(), source("github:moved/old", "ccc")),
        ]);
        let mut home = BTreeMap::from([
            ("acme".to_owned(), declared("github:acme/set", true)),
            ("moved".to_owned(), declared("github:moved/new", true)),
        ]);
        let followed = followed(&home, &system);
        assert_eq!(followed.keys().collect::<Vec<_>>(), ["acme", "grapes"]);
        assert_eq!(followed["grapes"].rev.as_deref(), Some("3a9f2c1"));

        home.insert(
            "grapes".to_owned(),
            declared(crate::places::GRAPES_URL, false),
        );
        assert_eq!(
            super::followed(&home, &system).keys().collect::<Vec<_>>(),
            ["acme"]
        );
        assert!(super::followed(&home, &BTreeMap::new()).is_empty());
    }

    #[test]
    fn a_home_with_its_own_grapes_asks_for_bare_names_at_its_version() {
        let references = ["jq".to_owned(), "github:acme/set#tool".to_owned()];
        assert_eq!(
            crate::run::pinned_references("github:wrath-os/grapes", "1d06008", &references),
            ["github:wrath-os/grapes/1d06008#jq", "github:acme/set#tool"]
        );
    }

    #[test]
    fn a_plan_and_status_say_when_the_home_moves_with_the_system() {
        let model =
            |rev: &str| json!({"sources": {"grapes": {"rev": rev, "hash": format!("{rev}-hash")}}});
        let followed = BTreeMap::from([(
            "grapes".to_owned(),
            source(crate::places::GRAPES_URL, "3a9f2c1"),
        )]);
        let (old, new) = (model("1d06008"), model("3a9f2c1"));
        assert_eq!(
            source_changes(Some(&old), &new, &followed),
            ["sources", "  grapes 1d06008 -> 3a9f2c1, with the system"]
        );
        assert_eq!(
            source_changes(Some(&old), &new, &BTreeMap::new()),
            ["sources", "  grapes 1d06008 -> 3a9f2c1"]
        );
        assert!(source_changes(Some(&new), &new, &followed).is_empty());
        assert!(source_changes(None, &new, &followed).is_empty());

        assert_eq!(
            behind(Some(&old), &followed),
            [
                "the system has grapes 3a9f2c1, and this home 1d06008; `wrath apply` moves it with \
              the system"
            ]
        );
        assert!(behind(Some(&new), &followed).is_empty());
    }

    #[test]
    fn a_file_the_system_writes_for_the_user_is_not_the_homes_to_write() {
        let system = BTreeSet::from([
            PathBuf::from(".config/git/config"),
            PathBuf::from(".config/systemd/user/syncthing.service"),
        ]);
        let home = json!({
            "files": {"~/.config/git/config": {}, "~/.config/helix/config.toml": {}},
            "units": {"syncthing.service": {}},
        });
        assert_eq!(
            clashes(&system, &home),
            [
                ".config/git/config",
                ".config/systemd/user/syncthing.service"
            ]
        );
        assert!(clashes(&BTreeSet::new(), &home).is_empty());
    }
}
