//! A machine's generations in wrath's store: each one a link in `/wrath/system/generations` named
//! by its number, `/wrath/system/current` naming the current one, and the systems themselves in
//! `/wrath/store`. The records live beside the store, so a root erased at every boot keeps them.
//! Making one current and switching to it, trying one for a while, rolling back, and collecting
//! what no generation uses any more.

use std::collections::BTreeSet;
use std::fs;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wrath_build::store::{Lab, STORE_DIR, StorePath, is_entry};
use wrath_build::whole;

use crate::activate::{BOOTED, CURRENT, GENERATIONS, RUNNING, Unfinished, generations, run};

/// The root of the machine wrath runs on.
const ROOT: &str = "/";

/// Whether this machine's generations are in wrath's store, which its first `apply` starts.
pub fn here_in_store() -> bool {
    Path::new(ROOT).join(GENERATIONS).is_dir()
}

/// Refuses to change generations on a machine that has none yet.
fn require_generations() -> Result<(), String> {
    if here_in_store() {
        Ok(())
    } else {
        Err(
            "this machine has no generations in wrath's store yet; `wrath apply` makes the first"
                .into(),
        )
    }
}

/// A system being tried, kept from collection while no generation has it.
const TRYING: &str = "wrath/system/trying";

/// Held while the generations change, so two changes never take the same number and a clean never
/// runs in the middle of a switch.
const LOCK: &str = "wrath/system/lock";

/// How long a store path is kept after it arrives though nothing uses it yet, such as a system
/// copied in for a switch that hasn't made it a generation.
const GRACE: Duration = Duration::from_secs(3600);

/// The timer that switches back from a system being tried.
const TRY_TIMER: &str = "wrath-try";

/// Who asked for a change, when the agent runs wrath for another machine's caller.
pub(crate) const CALLER: &str = "WRATH_CALLER";

/// Every name a rule could have for that caller, as a JSON list such as `["name:home", "tag:ops"]`,
/// or `["root"]`. A module's command that decides by who asks goes by these.
pub(crate) const CALLER_IS: &str = "WRATH_CALLER_IS";

/// Waits for any other change to the generations of the machine at `root`, saying whose it is,
/// then holds them until the returned file is dropped.
fn lock(root: &Path) -> Result<fs::File, String> {
    let path = root.join(LOCK);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut file = whole::draft::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if file.try_lock().is_err() {
        let held_by = fs::read_to_string(&path).unwrap_or_default();
        let held_by = held_by.trim();
        if held_by.is_empty() {
            eprintln!("waiting for another change to this machine's generations to finish");
        } else {
            eprintln!("waiting for {held_by} to finish changing this machine's generations");
        }
        file.lock()
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let _ = file
        .set_len(0)
        .and_then(|()| writeln!(file, "{}", holder()));
    Ok(file)
}

/// Who's changing the machine, as a wait for it says.
fn holder() -> String {
    let who = std::env::var(CALLER)
        .or_else(|_| std::env::var("SUDO_USER"))
        .unwrap_or_else(|_| "root".into());
    format!("{who} (wrath, pid {})", std::process::id())
}

/// One of the machine's generations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub number: u32,
    /// When it was made, as `2026-11-10 14:03:22` in UTC.
    pub created: String,
    pub current: bool,
    /// Whether it's the system running or the one that booted, which can differ from the current
    /// one after a boot fell back to an older generation.
    pub in_use: bool,
    /// Whether it's the system running now. Several generations can be the same system.
    pub running: bool,
    /// The hash of the model it was built from.
    pub model_hash: Option<String>,
    /// Where its configuration came from, when that was kept.
    pub from: Option<crate::config_from::ConfigFrom>,
}

impl std::fmt::Display for Generation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hash = self
            .model_hash
            .as_deref()
            .map_or("not built by wrath", |hash| &hash[..hash.len().min(12)]);
        write!(f, "{:>4}  {}  model {hash}", self.number, self.created)?;
        if self.current {
            write!(f, "  (current)")?;
        }
        Ok(())
    }
}

/// The hash of the running system's model, when wrath built the running system.
pub fn running_model_hash() -> Option<String> {
    fs::read_to_string(Path::new(ROOT).join(RUNNING).join(MODEL_HASH)).ok()
}

/// The running system's model file, when wrath built the running system.
pub fn running_model() -> Option<PathBuf> {
    let path = Path::new(ROOT).join(RUNNING).join(MODEL);
    path.exists().then_some(path)
}

/// The switch to the running system that failed partway, until a switch succeeds or the machine
/// boots.
pub fn unfinished() -> Option<Unfinished> {
    Unfinished::of_running(Path::new(ROOT))
}

/// The model a switch compares against: the one an unfinished switch to the running system
/// started from, so the plan shows what that switch didn't finish, or else the running one.
pub fn switching_from_model() -> Option<PathBuf> {
    match unfinished() {
        Some(unfinished) => unfinished
            .from
            .map(|from| from.join(MODEL))
            .filter(|path| path.exists()),
        None => running_model(),
    }
}

/// What the running system says it was built from, when it says.
pub fn running_built_from() -> Option<String> {
    let keys = wrath_build::graph::PACKAGE_KEYS;
    fs::read_to_string(Path::new(ROOT).join(RUNNING).join(keys)).ok()
}

/// Where a system keeps its model and the model's hash.
pub(crate) const MODEL: &str = "etc/wrath/model.json";
const MODEL_HASH: &str = "etc/wrath/model-hash";

/// Every generation of this machine, oldest first.
pub fn history() -> Result<Vec<Generation>, String> {
    if !here_in_store() {
        return Ok(Vec::new());
    }
    history_at(Path::new(ROOT))
}

/// Every generation of the machine at `root`, oldest first.
fn history_at(root: &Path) -> Result<Vec<Generation>, String> {
    let (listed, current) = generations(root)?;
    listed
        .into_iter()
        .map(|(number, link)| {
            let created = fs::symlink_metadata(&link)
                .and_then(|metadata| metadata.modified())
                .map_err(|e| format!("{}: {e}", link.display()))?;
            let seconds = created
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let system = system_of(root, &link)?;
            let target = fs::read_link(&link).ok();
            let links_here = |name: &str| fs::read_link(root.join(name)).ok() == target;
            let running = links_here(RUNNING);
            let in_use = running || links_here(BOOTED);
            Ok(Generation {
                number,
                created: utc(seconds),
                current: number == current,
                in_use,
                running,
                model_hash: fs::read_to_string(system.join(MODEL_HASH)).ok(),
                from: crate::config_from::of(root, number),
            })
        })
        .collect()
}

/// The generation with model `hash` that the boot loader gave up on, when that's the last one it
/// did.
pub fn failed_to_boot(hash: &str) -> Option<u32> {
    let generations = history().ok()?;
    let failed = crate::boot_failed::get(Path::new(ROOT), &generations)?.generation;
    let generation = generations.iter().find(|g| g.number == failed)?;
    (generation.model_hash.as_deref() == Some(hash)).then_some(failed)
}

/// Whether the last generation the boot loader gave up on has the model of `system`.
pub fn didnt_boot(system: &Path) -> bool {
    let hash = fs::read_to_string(system.join(MODEL_HASH));
    hash.is_ok_and(|hash| failed_to_boot(&hash).is_some())
}

/// Reboots the machine, without waiting for it.
pub fn reboot() -> Result<(), String> {
    run(Command::new("systemctl").args(["--no-block", "reboot"]))
}

/// Where generation `number` of this machine keeps its model.
pub fn generation_model(number: u32) -> Result<PathBuf, String> {
    require_generations()?;
    let root = Path::new(ROOT);
    let link = root.join(GENERATIONS).join(number.to_string());
    Ok(system_of(root, &link)?.join(MODEL))
}

/// The system `link` names, under `root`.
fn system_of(root: &Path, link: &Path) -> Result<PathBuf, String> {
    let target = fs::read_link(link).map_err(|e| format!("{}: {e}", link.display()))?;
    Ok(root.join(target.strip_prefix("/").unwrap_or(&target)))
}

/// Adds `system`, a path in `/wrath/store`, as the newest generation and makes it current. Returns
/// its number. A system that is the current generation already stays that one.
pub fn add(root: &Path, system: &Path) -> Result<u32, String> {
    if !system.starts_with(STORE_DIR) {
        return Err(format!(
            "{} isn't in {STORE_DIR}; copy it in first",
            system.display()
        ));
    }
    let (listed, current) = generations(root)?;
    let current_link = root.join(GENERATIONS).join(current.to_string());
    if fs::read_link(&current_link).is_ok_and(|target| target == system) {
        return Ok(current);
    }
    let number = listed.last().map_or(1, |(last, _)| last + 1);
    symlink(system, root.join(GENERATIONS).join(number.to_string()))
        .map_err(|e| format!("generation {number}: {e}"))?;
    make_current(root, number)?;
    crate::boot_failed::forget_for(root, number)?;
    // A new current generation boots next, not one waiting for a try.
    crate::boot_trial::forget(root);
    Ok(number)
}

/// Adds `system` as a new generation, without making it current, and has the boot loader start
/// it once, at the next boot. Needs root. Returns its number.
pub fn try_boot(system: &Path) -> Result<u32, String> {
    let root = Path::new(ROOT);
    let _held = lock(root)?;
    crate::secure_boot::check(root, system)?;
    let (listed, current) = generations(root)?;
    if listed.iter().any(|(number, link)| {
        *number == current && fs::read_link(link).is_ok_and(|to| to == system)
    }) {
        return Err(format!(
            "it's generation {current}, the current one, already"
        ));
    }
    let number = listed.last().map_or(1, |(last, _)| last + 1);
    symlink(system, root.join(GENERATIONS).join(number.to_string()))
        .map_err(|e| format!("generation {number}: {e}"))?;
    crate::config_from::keep(root, number)?;
    crate::boot_trial::set(root, number)?;
    switch(system, "boot")?;
    // The boot loader names an entry without the count of tries it keeps in the file's name.
    run(Command::new(system.join("systemd/bin/bootctl"))
        .arg("set-oneshot")
        .arg(format!("wrath-{number}.conf")))?;
    Ok(number)
}

/// Makes the generation tried at this boot current. Returns its number.
pub fn keep_boot_trial() -> Result<u32, String> {
    let root = Path::new(ROOT);
    let _held = lock(root)?;
    match crate::boot_trial::state(root, &history_at(root)?) {
        Some(crate::boot_trial::Trial::Running(number)) => {
            make_current(root, number)?;
            crate::boot_failed::forget_for(root, number)?;
            crate::boot_trial::forget(root);
            switch(&root.join(CURRENT), "boot")?;
            Ok(number)
        }
        Some(other) => Err(other.to_string()),
        None => Err("no system is being tried".into()),
    }
}

/// Makes generation `number` the current one, in one step.
fn make_current(root: &Path, number: u32) -> Result<(), String> {
    let current = root.join(CURRENT);
    whole::link(Path::new(&format!("generations/{number}")), &current)
        .map_err(|e| format!("{}: {e}", current.display()))
}

/// The generation before the current one.
fn previous(root: &Path) -> Result<u32, String> {
    let (listed, current) = generations(root)?;
    listed
        .iter()
        .map(|(number, _)| *number)
        .filter(|number| *number < current)
        .max()
        .ok_or_else(|| format!("generation {current} is the oldest there is"))
}

/// The generation a rollback goes to: `to`, which may be the current one, or else the one before.
fn rollback_target(root: &Path, to: Option<u32>) -> Result<u32, String> {
    let Some(to) = to else {
        return previous(root);
    };
    let (listed, _) = generations(root)?;
    if listed.iter().any(|(number, _)| *number == to) {
        Ok(to)
    } else {
        Err(format!(
            "there's no generation {to}; `wrath history` lists them"
        ))
    }
}

/// What to say when switching to generation `number` failed after it became current. `boots`
/// says whether its boot entry was written, so it's the boot default. `previous` is where a plain
/// rollback goes, when it's worth saying.
fn switch_failed(number: u32, boots: bool, previous: Option<u32>, error: String) -> String {
    let next = match previous {
        Some(previous) => format!("`wrath rollback` goes back to {previous}"),
        None => format!("`wrath rollback {number}` tries it again"),
    };
    let boots = if boots {
        "and boots next"
    } else {
        "but its boot entry wasn't written, so it doesn't boot next"
    };
    format!(
        "{error}\ngeneration {number} is current {boots}; switching to it failed partway; \
         {next}"
    )
}

/// Whether generation `number` has a boot entry at `root`. A machine without one, such as a VM
/// booted directly, boots the current generation.
fn has_boot_entry(root: &Path, number: u32) -> bool {
    let Ok(entries) = fs::read_dir(root.join("boot/loader/entries")) else {
        return true;
    };
    let (plain, counted) = (format!("wrath-{number}."), format!("wrath-{number}+"));
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.starts_with(&plain) || name.starts_with(&counted)
    })
}

/// Makes `system` the current generation and switches to it. Needs root.
pub fn activate(system: &Path) -> Result<(), String> {
    let root = Path::new(ROOT);
    let _held = lock(root)?;
    crate::secure_boot::check(root, system)?;
    let number = add(root, system)?;
    crate::config_from::keep(root, number)?;
    switch(system, "switch")
        .map_err(|e| switch_failed(number, has_boot_entry(root, number), previous(root).ok(), e))
}

/// Makes `system` the current generation, the one booted next, without switching to it now.
/// Returns its number. Needs root.
pub fn activate_boot(system: &Path) -> Result<u32, String> {
    let root = Path::new(ROOT);
    let _held = lock(root)?;
    crate::secure_boot::check(root, system)?;
    let number = add(root, system)?;
    crate::config_from::keep(root, number)?;
    switch(system, "boot")?;
    Ok(number)
}

/// Goes back to generation `to`, or the one before the current one, and switches to it. Needs
/// root.
pub fn rollback(to: Option<u32>) -> Result<u32, String> {
    require_generations()?;
    let root = Path::new(ROOT);
    let _held = lock(root)?;
    let number = rollback_target(root, to)?;
    let system = system_of(root, &root.join(GENERATIONS).join(number.to_string()))?;
    crate::secure_boot::check(root, &system).map_err(|e| format!("generation {number}: {e}"))?;
    let failed = crate::boot_failed::now(root, &history_at(root)?);
    make_current(root, number)?;
    crate::boot_trial::forget(root);
    // Going back from a generation that didn't boot is when it's worth keeping a record of it.
    match failed.filter(|failed| failed.generation != number) {
        Some(failed) => crate::boot_failed::record(root, failed, number, now_utc())?,
        None => crate::boot_failed::forget_for(root, number)?,
    }
    switch(&root.join(CURRENT), "switch")
        .map_err(|e| switch_failed(number, has_boot_entry(root, number), None, e))?;
    Ok(number)
}

/// Switches to `system` without making it a generation, so a timer switching back after
/// `seconds`, `rollback`, or a reboot all return to the current generation. Trying while a
/// system is being tried tries this one in its place, with the timer starting over, as watching
/// does on each save. Needs root.
pub fn try_system(system: &Path, seconds: u64) -> Result<(), String> {
    require_generations()?;
    let _held = lock(Path::new(ROOT))?;
    stop_trial();
    let root = Path::new(ROOT);
    let trying_link = root.join(TRYING);
    let _ = fs::remove_file(&trying_link);
    symlink(system, &trying_link).map_err(|e| format!("{}: {e}", trying_link.display()))?;
    if let Err(message) = switch(system, "test") {
        let _ = fs::remove_file(&trying_link);
        let _ = switch(&root.join(CURRENT), "switch");
        return Err(message);
    }
    run(Command::new("systemd-run")
        .arg(format!("--unit={TRY_TIMER}"))
        .arg(format!("--on-active={seconds}s"))
        .args([
            "--timer-property=AccuracySec=1s",
            "--description=wrath: end a try",
        ])
        .arg(root.join(CURRENT).join("bin/switch-to-configuration"))
        .arg("switch"))
}

/// Whether a system is being tried, with a timer waiting to switch back from it.
pub fn trying() -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet"])
        .arg(format!("{TRY_TIMER}.timer"))
        .status()
        .is_ok_and(|status| status.success())
}

/// Which boot this is: an id every boot has its own of.
pub fn boot_id() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_owned())
}

/// The units that failed, or `None` when systemd doesn't say.
pub fn failed_units() -> Option<Vec<String>> {
    let listed = Command::new("systemctl")
        .args(["list-units", "--failed", "--no-pager", "--output=json"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).ok()?;
    let units = listed.as_array()?.iter();
    Some(
        units
            .filter_map(|unit| unit["unit"].as_str().map(str::to_owned))
            .collect(),
    )
}

/// Makes the system being tried the current generation and the boot default. Returns its number.
pub fn keep_trial() -> Result<u32, String> {
    if !trying() {
        return Err("no system is being tried".into());
    }
    let _held = lock(Path::new(ROOT))?;
    let root = Path::new(ROOT);
    // The timer stops only once the tried system is a generation: anything failing before that
    // leaves it running, and it switches back as it would have.
    let tried = fs::read_link(root.join(TRYING)).map_err(|e| format!("{TRYING}: {e}"))?;
    let number = add(root, &tried)?;
    stop_trial();
    switch(&tried, "boot")?;
    let _ = fs::remove_file(root.join(TRYING));
    Ok(number)
}

/// Switches back from the system being tried to the current generation. Returns its number.
pub fn end_trial() -> Result<u32, String> {
    require_generations()?;
    let _held = lock(Path::new(ROOT))?;
    stop_trial();
    let root = Path::new(ROOT);
    switch(&root.join(CURRENT), "switch")?;
    let _ = fs::remove_file(root.join(TRYING));
    Ok(generations(root)?.1)
}

fn stop_trial() {
    let _ = run(Command::new("systemctl")
        .arg("stop")
        .arg(format!("{TRY_TIMER}.timer")));
}

/// Removes generations `numbers` from the machine at `root`, and every path in its store that no
/// generation left, the running system, one being tried or what people keep (`people`) uses.
/// Returns how many paths went. The current generation can't be removed.
pub fn remove(
    root: &Path,
    numbers: &[u32],
    grace: Duration,
    people: &BTreeSet<StorePath>,
) -> Result<usize, String> {
    let (_, current) = generations(root)?;
    if numbers.contains(&current) {
        return Err(format!("generation {current} is the current one"));
    }
    for number in numbers {
        let link = root.join(GENERATIONS).join(number.to_string());
        fs::remove_file(&link).map_err(|e| format!("{}: {e}", link.display()))?;
        crate::config_from::forget(root, *number);
    }
    let (left, _) = generations(root)?;
    let starts = left
        .into_iter()
        .map(|(_, link)| link)
        .chain([TRYING, RUNNING, BOOTED].map(|link| root.join(link)));
    let lab = Lab::new(root.join("wrath"));
    let mut used = BTreeSet::new();
    for link in starts {
        let Ok(target) = fs::read_link(&link) else {
            continue;
        };
        if let Some(path) = store_path(&target) {
            used.extend(wrath_build::chain::runtime_closure(&lab, &path)?);
        }
    }
    for path in people {
        if lab.on_host(path).exists() && !used.contains(path) {
            used.extend(wrath_build::chain::runtime_closure(&lab, path)?);
        }
    }
    let store = root.join("wrath/store");
    let mut removed = 0;
    for entry in fs::read_dir(&store).map_err(|e| format!("{}: {e}", store.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", store.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Only store paths are collected, whatever else is there.
        if !is_entry(&name) || used.contains(&StorePath::from_hash(&name)) {
            continue;
        }
        let path = entry.path();
        if arrived_within(&path, grace) {
            continue;
        }
        wrath_build::collect::remove_entry(&path)?;
        removed += 1;
    }
    Ok(removed)
}

/// Whether `path` came into the store less than `grace` ago. Its status-change time says when: a
/// copy keeps the time a file was last modified, but never this one.
fn arrived_within(path: &Path, grace: Duration) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let arrived = UNIX_EPOCH + Duration::from_secs(u64::try_from(meta.ctime()).unwrap_or(0));
    SystemTime::now()
        .duration_since(arrived)
        .is_ok_and(|age| age < grace)
}

/// The store path a link's target is in, such as `/wrath/store/<hash>/sw`.
fn store_path(target: &Path) -> Option<StorePath> {
    let mut parts = target.strip_prefix(STORE_DIR).ok()?.components();
    let hash = parts.next()?.as_os_str().to_str()?;
    is_entry(hash).then(|| StorePath::from_hash(hash))
}

/// Removes generations `numbers` from this machine, writes the boot entries again and collects
/// what nothing uses, keeping what people asked for within `unused_for` or still use. Needs
/// root.
pub fn clean(numbers: &[u32], unused_for: Duration) -> Result<String, String> {
    require_generations()?;
    let root = Path::new(ROOT);
    let _held = lock(root)?;
    let (people, _recording) = crate::roots::kept(root, Path::new("/proc"), unused_for)?;
    let removed = remove(root, numbers, GRACE, &people)?;
    if !numbers.is_empty() {
        switch(&root.join(CURRENT), "boot")?;
    }
    Ok(format!("{removed} store paths removed"))
}

/// Installs `system`, already built and in this machine's store, onto the filesystems mounted at
/// `target`: copies what it needs into their store, makes it their first generation, and has its
/// own wrath put the boot loader and its entries in place. Needs root.
pub fn install(system: &Path, target: &Path) -> Result<(), String> {
    if !system.starts_with(STORE_DIR) {
        return Err(format!(
            "{} isn't in {STORE_DIR}; build it with wrath first",
            system.display()
        ));
    }
    copy_onto(Path::new(ROOT), system, target)?;
    crate::config_from::keep(target, 1)?;
    println!("installing the boot loader");
    // What it says, such as a note on Secure Boot, goes straight to stderr.
    let status = Command::new(system.join("bin/wrath"))
        .args(["activate", "--mode", "install", "--root"])
        .arg(target)
        .arg(system)
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("could not install the boot loader: {e}"))?;
    if !status.success() {
        return Err(format!("installing the boot loader failed ({status})"));
    }
    Ok(())
}

/// Copies `system` and every store path it refers to from the store under `from` into the one
/// under `target`, and makes it generation 1 there. Paths already there are left alone.
pub(crate) fn copy_onto(from: &Path, system: &Path, target: &Path) -> Result<(), String> {
    let generation = copy_closure(from, system, target)?;
    let generations = target.join(GENERATIONS);
    fs::create_dir_all(&generations).map_err(|e| format!("{}: {e}", generations.display()))?;
    let first = generations.join("1");
    let _ = fs::remove_file(&first);
    symlink(generation.inside(), &first).map_err(|e| format!("{}: {e}", first.display()))?;
    make_current(target, 1)
}

/// Copies `system` and every store path it refers to from the store under `from` into the one
/// under `target`, with the records of their builds, leaving its generations alone.
pub(crate) fn copy_closure(from: &Path, system: &Path, target: &Path) -> Result<StorePath, String> {
    let generation = store_path(system)
        .ok_or_else(|| format!("{} isn't a system in {STORE_DIR}", system.display()))?;
    let store = target.join("wrath/store");
    fs::create_dir_all(&store).map_err(|e| format!("{}: {e}", store.display()))?;
    let lab = Lab::new(from.join("wrath"));
    let closure = wrath_build::chain::runtime_closure(&lab, &generation)?;
    let missing: Vec<_> = closure
        .iter()
        .filter(|path| !store.join(path.hash()).exists())
        .collect();
    let partial = |path: &StorePath| store.join(format!(".partial-{}", path.hash()));
    // A count that moves on a terminal, and one line elsewhere, such as in a log. On stderr, since
    // the agent answers on stdout.
    let terminal = std::io::stderr().is_terminal();
    let total = missing.len();
    if !terminal {
        eprintln!("copying the system: {total} store paths");
    }
    for (n, path) in missing.iter().enumerate() {
        if terminal {
            eprint!("\rcopying the system: {} of {total} store paths", n + 1);
            let _ = std::io::stderr().flush();
        }
        let partial = partial(path);
        if partial.exists() {
            fs::remove_dir_all(&partial).map_err(|e| format!("{}: {e}", partial.display()))?;
        }
        run(Command::new("cp")
            .args(["-a", "--reflink=auto"])
            .arg(lab.on_host(path))
            .arg(&partial))?;
    }
    // Named once they're all on the disk, so installing again after a power cut finds none of
    // them half there.
    whole::on_disk(&store).map_err(|e| format!("{}: {e}", store.display()))?;
    for path in &missing {
        let at = store.join(path.hash());
        whole::draft::rename(partial(path), &at).map_err(|e| format!("{}: {e}", at.display()))?;
    }
    if terminal && total > 0 {
        eprintln!();
    }
    // So the installed machine knows which builds it has, as the one it's installed from does.
    let work = wrath_build::image::WORK;
    let records = Lab::new(from.join(work));
    wrath_build::records::copy_system(&records, &generation, &closure, &target.join(work))?;
    Ok(generation)
}

/// Runs `system`'s switch in `mode`: `switch`, `test` or `boot`. What it says goes straight to
/// stderr, as it says it, with its own notes and errors, so a failure here only says that it
/// failed.
fn switch(system: &Path, mode: &str) -> Result<(), String> {
    let status = Command::new(system.join("bin/switch-to-configuration"))
        .arg(mode)
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("could not switch to {}: {e}", system.display()))?;
    if status.success() {
        return Ok(());
    }
    Err(format!("switching failed ({status})"))
}

/// Now, as `2026-11-10 14:03:22` in UTC.
pub fn now_utc() -> String {
    utc(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs()))
}

/// Seconds since 1970 as `2026-11-10 14:03:22`, in UTC.
pub(crate) fn utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    // Days to a civil date, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine with a generation for each of `systems`, by store name, the last current.
    fn machine(systems: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(GENERATIONS)).unwrap();
        for (n, name) in systems.iter().enumerate() {
            let system = root.join("wrath/store").join(name);
            fs::create_dir_all(system.join("etc/wrath")).unwrap();
            fs::write(system.join("etc/wrath/model-hash"), format!("hash-{name}")).unwrap();
            let link = root.join(GENERATIONS).join((n + 1).to_string());
            symlink(format!("/wrath/store/{name}"), link).unwrap();
        }
        symlink(format!("generations/{}", systems.len()), root.join(CURRENT)).unwrap();
        dir
    }

    fn hash(tag: char) -> String {
        tag.to_string().repeat(40)
    }

    #[test]
    fn whoever_holds_the_generations_is_written_down_for_whoever_waits() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock(dir.path()).unwrap();
        let holder = fs::read_to_string(dir.path().join(LOCK)).unwrap();
        assert!(
            holder.ends_with(&format!(" (wrath, pid {})\n", std::process::id())),
            "{holder}"
        );
        drop(held);
        // The next one replaces it, rather than adding to it.
        let _held = lock(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join(LOCK)).unwrap(), holder);
    }

    #[test]
    fn history_lists_each_generation_with_its_model_and_the_current_one() {
        let dir = machine(&[&hash('a'), &hash('b')]);
        let listed = history_at(dir.path()).unwrap();
        let summary: Vec<(u32, bool, Option<&str>)> = listed
            .iter()
            .map(|g| (g.number, g.current, g.model_hash.as_deref()))
            .collect();
        let (a, b) = (format!("hash-{}", hash('a')), format!("hash-{}", hash('b')));
        assert_eq!(
            summary,
            [(1, false, Some(a.as_str())), (2, true, Some(b.as_str()))]
        );
        assert_eq!(listed[0].created.len(), "2026-11-10 14:03:22".len());
    }

    #[test]
    fn adding_a_system_makes_it_the_newest_generation_and_current() {
        let dir = machine(&[&hash('a')]);
        let system = format!("/wrath/store/{}", hash('b'));
        fs::create_dir_all(dir.path().join(&system[1..])).unwrap();
        assert_eq!(add(dir.path(), Path::new(&system)).unwrap(), 2);
        let (_, current) = generations(dir.path()).unwrap();
        assert_eq!(current, 2);
        // Adding the current system again changes nothing.
        assert_eq!(add(dir.path(), Path::new(&system)).unwrap(), 2);
        assert_eq!(generations(dir.path()).unwrap().0.len(), 2);
    }

    #[test]
    fn only_a_system_in_the_store_can_become_a_generation() {
        let dir = machine(&[&hash('a')]);
        let error = add(dir.path(), Path::new("/home/me/system")).unwrap_err();
        assert!(error.contains("isn't in /wrath/store"), "{error}");
    }

    #[test]
    fn the_previous_generation_is_the_newest_before_the_current_one() {
        let dir = machine(&[&hash('a'), &hash('b'), &hash('c')]);
        make_current(dir.path(), 2).unwrap();
        assert_eq!(previous(dir.path()).unwrap(), 1);
        make_current(dir.path(), 1).unwrap();
        let error = previous(dir.path()).unwrap_err();
        assert!(error.contains("oldest"), "{error}");
    }

    #[test]
    fn a_rollback_goes_to_the_generation_named_or_the_one_before() {
        let dir = machine(&[&hash('a'), &hash('b'), &hash('c')]);
        assert_eq!(rollback_target(dir.path(), None).unwrap(), 2);
        assert_eq!(rollback_target(dir.path(), Some(1)).unwrap(), 1);
        // The current one again, which is how a switch that failed is tried again.
        assert_eq!(rollback_target(dir.path(), Some(3)).unwrap(), 3);
        let error = rollback_target(dir.path(), Some(7)).unwrap_err();
        assert!(error.contains("no generation 7"), "{error}");
    }

    #[test]
    fn a_failed_switch_says_what_is_current_and_how_to_go_on() {
        let after_apply = switch_failed(4, true, Some(3), "nginx.service failed".into());
        assert!(
            after_apply.contains("generation 4 is current"),
            "{after_apply}"
        );
        assert!(
            after_apply.contains("`wrath rollback` goes back to 3"),
            "{after_apply}"
        );
        let after_rollback = switch_failed(2, true, None, "nginx.service failed".into());
        assert!(
            after_rollback.contains("`wrath rollback 2`"),
            "{after_rollback}"
        );
        let unbootable = switch_failed(5, false, Some(4), "no space left on device".into());
        assert!(unbootable.contains("doesn't boot next"), "{unbootable}");
    }

    #[test]
    fn a_generation_boots_next_only_with_its_entry() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            has_boot_entry(dir.path(), 3),
            "no ESP, so the current one boots"
        );
        let entries = dir.path().join("boot/loader/entries");
        fs::create_dir_all(&entries).unwrap();
        fs::write(entries.join("wrath-3+3.conf"), "").unwrap();
        fs::write(entries.join("wrath-12.conf"), "").unwrap();
        assert!(has_boot_entry(dir.path(), 3));
        assert!(has_boot_entry(dir.path(), 12));
        assert!(!has_boot_entry(dir.path(), 1));
        assert!(!has_boot_entry(dir.path(), 4));
    }

    #[test]
    fn removing_generations_collects_only_what_nothing_else_uses() {
        let dir = machine(&[&hash('a'), &hash('b')]);
        let root = dir.path();
        // `b` uses `c`; `a` uses `d`; `e` nothing uses.
        for (system, uses) in [(hash('b'), hash('c')), (hash('a'), hash('d'))] {
            let path = root.join("wrath/store").join(&system).join("sw");
            fs::write(path, format!("/wrath/store/{uses}/bin/tool\n")).unwrap();
        }
        for name in [hash('c'), hash('d'), hash('e')] {
            fs::create_dir_all(root.join("wrath/store").join(name)).unwrap();
        }
        assert_eq!(
            remove(root, &[1], Duration::ZERO, &BTreeSet::new()).unwrap(),
            3
        );
        let left: BTreeSet<String> = fs::read_dir(root.join("wrath/store"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, BTreeSet::from([hash('b'), hash('c')]));
        assert!(
            remove(root, &[2], Duration::ZERO, &BTreeSet::new())
                .unwrap_err()
                .contains("current")
        );
    }

    #[test]
    fn what_people_keep_survives_a_clean_with_what_it_uses() {
        let dir = machine(&[&hash('a')]);
        let root = dir.path();
        // Someone's `jq`, `c`, uses `d`; `e` nobody keeps.
        let jq = root.join("wrath/store").join(hash('c'));
        fs::create_dir_all(&jq).unwrap();
        fs::write(
            jq.join("jq"),
            format!("/wrath/store/{}/lib/libonig.so\n", hash('d')),
        )
        .unwrap();
        for name in [hash('d'), hash('e')] {
            fs::create_dir_all(root.join("wrath/store").join(name)).unwrap();
        }
        let people = BTreeSet::from([StorePath::from_hash(&hash('c'))]);
        assert_eq!(remove(root, &[], Duration::ZERO, &people).unwrap(), 1);
        assert!(!root.join("wrath/store").join(hash('e')).exists());
        assert!(root.join("wrath/store").join(hash('d')).exists());
    }

    #[test]
    fn a_store_path_that_just_arrived_survives_a_clean() {
        let dir = machine(&[&hash('a')]);
        let root = dir.path();
        // Copied in for a switch that hasn't made it a generation yet.
        fs::create_dir_all(root.join("wrath/store").join(hash('f'))).unwrap();
        assert_eq!(
            remove(root, &[], Duration::from_secs(3600), &BTreeSet::new()).unwrap(),
            0
        );
        assert!(root.join("wrath/store").join(hash('f')).exists());
        assert_eq!(
            remove(root, &[], Duration::ZERO, &BTreeSet::new()).unwrap(),
            1
        );
    }

    #[test]
    fn changes_to_the_generations_wait_for_each_other() {
        let dir = machine(&[&hash('a')]);
        let held = lock(dir.path()).unwrap();
        assert!(
            fs::File::open(dir.path().join(LOCK))
                .unwrap()
                .try_lock()
                .is_err()
        );
        drop(held);
        // A child another test's thread forked while the lock was held has it too, until it execs.
        let free = (0..200).any(|_| {
            let free = fs::File::open(dir.path().join(LOCK))
                .unwrap()
                .try_lock()
                .is_ok();
            if !free {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            free
        });
        assert!(free, "the lock is still held");
    }

    #[test]
    fn installing_copies_what_the_system_needs_and_makes_it_the_first_generation() {
        let dir = machine(&[&hash('a')]);
        let from = dir.path();
        let system = from.join("wrath/store").join(hash('a'));
        fs::write(
            system.join("sw"),
            format!("/wrath/store/{}/bin/tool\n", hash('b')),
        )
        .unwrap();
        for name in [hash('b'), hash('c')] {
            fs::create_dir_all(from.join("wrath/store").join(name)).unwrap();
        }
        // The system's build reached b, and a tool d that isn't in its closure; c is no part of it.
        let fixed = from.join("wrath/work/fixed");
        fs::create_dir_all(&fixed).unwrap();
        for name in [hash('b'), hash('c'), hash('d')] {
            fs::write(fixed.join(format!("{name}-built")), "").unwrap();
        }
        let records = Lab::new(from.join("wrath/work"));
        let (b, d) = (hash('b'), hash('d'));
        let system = StorePath::from_hash(&hash('a'));
        let keys = [(b.as_str(), Vec::new()), (d.as_str(), Vec::new())];
        wrath_build::records::keep(&records, &system, keys, &Default::default()).unwrap();
        let target = tempfile::tempdir().unwrap();
        let inside = PathBuf::from(format!("/wrath/store/{}", hash('a')));
        copy_onto(from, &inside, target.path()).unwrap();
        let store = target.path().join("wrath/store");
        assert!(store.join(hash('a')).join("etc/wrath/model-hash").is_file());
        assert!(store.join(hash('b')).is_dir());
        assert!(!store.join(hash('c')).exists(), "nothing uses c");
        let records = target.path().join("wrath/work/fixed");
        assert!(records.join(format!("{}-built", hash('b'))).is_file());
        assert!(records.join(format!("{}-built", hash('d'))).is_file());
        assert!(!records.join(format!("{}-built", hash('c'))).exists());
        let (listed, current) = generations(target.path()).unwrap();
        assert_eq!((listed.len(), current), (1, 1));
        assert_eq!(fs::read_link(&listed[0].1).unwrap(), inside);
    }

    #[test]
    fn seconds_read_as_a_utc_date() {
        assert_eq!(utc(0), "1970-01-01 00:00:00");
        assert_eq!(utc(1_794_319_402), "2026-11-10 14:03:22");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00:00");
    }
}
