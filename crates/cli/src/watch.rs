//! `apply --watch`: tries each save of the configuration on the machine. A save that only changes
//! settings is applied by itself; anything more shows the plan and asks first, as `apply` does.
//! Nothing becomes a generation until it's kept: stopping asks whether to keep what runs, and a
//! watcher that dies leaves a trial that switches back on its own.

use std::cell::RefCell;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use wrath_model::{Model, Plan};

use crate::generations::{self, Switch};
use crate::host::Remote;
use crate::switching as here;

/// How long a trial lasts after the last save or beat, so a watcher that dies switches back.
const TRIAL: u64 = 600;
/// How often a watcher with nothing to apply starts the trial's clock over.
const BEAT: Duration = Duration::from_secs(TRIAL / 2);
/// How often the configuration is looked at for a save.
const POLL: Duration = Duration::from_millis(200);
/// How long the writes of one save may be apart.
const SETTLE: Duration = Duration::from_millis(20);

/// The machine being watched for: this one, or another reached over SSH.
pub enum Machine<'a> {
    Here,
    Remote(&'a Remote),
}

impl Machine<'_> {
    /// The model of what the machine runs, a system being tried included.
    fn running(&self) -> Result<Option<Model>, String> {
        match self {
            Self::Here => Ok(here::running_model().and_then(|path| crate::read_model(&path).ok())),
            Self::Remote(remote) => remote.running_model(),
        }
    }

    /// Builds `model` here and tries it on the machine for [`TRIAL`] seconds.
    fn try_model(&self, model: &Model) -> Result<(), String> {
        let built = generations::build_generation(model, false)?;
        match self {
            Self::Here => here::try_system(&built, TRIAL),
            Self::Remote(remote) => remote.switch_built(&built, Switch::Try(TRIAL)),
        }
    }

    /// Makes what's being tried the current generation.
    fn keep(&self) -> Result<(), String> {
        match self {
            Self::Here => generations::keep().map(drop),
            Self::Remote(remote) => remote.roll_back_or_keep("keep", None),
        }
    }

    /// Switches back to the current generation.
    fn end(&self) -> Result<(), String> {
        match self {
            Self::Here => generations::rollback(None).map(drop),
            Self::Remote(remote) => remote.roll_back_or_keep("rollback", None),
        }
    }
}

/// What a watcher keeps between saves.
struct Watching<'a> {
    config: &'a Path,
    machine: Machine<'a>,
    /// The model the machine runs, as far as the watcher knows.
    running: Option<Model>,
    /// When the watcher last tried something, while a trial of its own runs.
    tried: Option<Instant>,
    /// Whether what a save builds has been worked out, or is being, or a save came first.
    ready: bool,
}

/// Watches `config`, evaluated by `evaluate` on each save, and tries what it describes on
/// `machine` until stopped with Ctrl-C.
pub fn watch(
    config: &Path,
    watched: &[PathBuf],
    machine: Machine<'_>,
    evaluate: impl Fn() -> Option<Model>,
) -> Result<ExitCode, String> {
    let watching = RefCell::new(Watching {
        config,
        running: machine.running()?,
        machine,
        tried: None,
        ready: false,
    });
    println!(
        "watching {}: a save that only changes settings is tried at once, anything more asks \
         first; Ctrl-C stops",
        config.display()
    );
    saves(
        watched,
        || watching.borrow_mut().save(&evaluate),
        || {
            let mut watching = watching.borrow_mut();
            if watching.tried.is_some_and(|at| at.elapsed() > BEAT) {
                watching.beat();
            }
        },
    )?;
    watching.into_inner().stop()
}

/// What a watch of `config` looks at for saves: the configuration, the modules it's evaluated
/// with, and each source its lock has on this machine's disk.
pub fn watched(config: &Path, modules: &Path) -> Vec<PathBuf> {
    let mut watched = vec![config.to_owned(), modules.to_owned()];
    if let Ok(Some(lock)) = crate::read_lock(config) {
        let local = lock
            .sources
            .values()
            .filter_map(|source| source.url.strip_prefix("path:"));
        watched.extend(local.map(|path| config.join(path)));
    }
    watched.sort();
    watched.dedup();
    watched
}

/// Calls `save` now and after each save to a file under `watched`, and `idle` between, until
/// Ctrl-C. The file system says when a file changes, where it can: a save is seen as it's
/// written, once the writes that make it have settled. Looking every [`POLL`] as well catches
/// what it doesn't say, such as a change on a network file system.
pub fn saves(
    watched: &[PathBuf],
    mut save: impl FnMut(),
    mut idle: impl FnMut(),
) -> Result<(), String> {
    let stopping = Arc::new(AtomicBool::new(false));
    let flag = stopping.clone();
    ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))
        .map_err(|e| format!("cannot watch for Ctrl-C: {e}"))?;
    let (changes, changed) = mpsc::channel();
    // Without a watcher, looking every `POLL` still sees every save.
    let _watcher = notify::recommended_watcher(move |_| {
        let _ = changes.send(());
    })
    .and_then(|mut watcher| {
        for path in watched.iter().filter(|path| path.exists()) {
            notify::Watcher::watch(&mut watcher, path, notify::RecursiveMode::Recursive)?;
        }
        Ok(watcher)
    })
    .ok();
    let look = || -> Vec<_> { watched.iter().flat_map(|path| fingerprint(path)).collect() };
    let mut seen = look();
    save();
    while !stopping.load(Ordering::SeqCst) {
        if changed.recv_timeout(POLL).is_ok() {
            // An editor writes a save in a few steps; the last one is what's tried.
            while changed.recv_timeout(SETTLE).is_ok() {}
        }
        let now = look();
        if now != seen {
            seen = now;
            save();
            // What was written while it ran is still seen: the next look compares against what
            // was there before it.
            while changed.try_recv().is_ok() {}
        } else {
            idle();
        }
    }
    Ok(())
}

impl Watching<'_> {
    /// Evaluates the configuration as saved and tries it, by itself when it only changes
    /// settings and otherwise after asking. A save that fails anywhere waits for the next.
    fn save(&mut self, evaluate: &impl Fn() -> Option<Model>) {
        let Some(model) = evaluate() else {
            println!("waiting for the next save");
            return;
        };
        if let Err(message) = self.offer(model) {
            crate::style::error(&message);
            println!("waiting for the next save");
        }
    }

    fn offer(&mut self, model: Model) -> Result<(), String> {
        let model = generations::locked(self.config, model)?;
        let plan = wrath_model::plan(self.running.as_ref().unwrap_or(&Model::default()), &model);
        if plan.is_empty() {
            println!("nothing to try: it runs this already");
            // What the next save builds is worked out while nothing is saved, after an
            // evaluation has said which caches to ask. A save that comes before it's done waits
            // for it rather than working it out again.
            if !std::mem::replace(&mut self.ready, true) {
                std::thread::spawn(move || generations::system_takes(&model));
            }
            return Ok(());
        }
        self.ready = true;
        let settings = self.running.is_some() && plan.settings_only();
        if !settings {
            crate::print_plan(&plan);
            if !generations::confirmed(false, "more than settings changed; try it?")? {
                println!("not tried");
                return Ok(());
            }
        }
        self.machine.try_model(&model)?;
        self.running = Some(model);
        self.tried = Some(Instant::now());
        if settings {
            let files: Vec<&str> = plan.files.iter().map(|file| file.name.as_str()).collect();
            println!("tried {}{}", files.join(", "), effect(&plan));
        } else {
            println!("tried it{}", effect(&plan));
        }
        Ok(())
    }

    /// Tries what runs again, so its trial doesn't end while the watcher is still going.
    fn beat(&mut self) {
        let Some(model) = &self.running else {
            return;
        };
        match self.machine.try_model(model) {
            Ok(()) => self.tried = Some(Instant::now()),
            Err(message) => crate::style::error(&message),
        }
    }

    /// Asks whether to keep what the watcher tried, and keeps it or switches back.
    fn stop(&self) -> Result<ExitCode, String> {
        println!();
        if self.tried.is_none() {
            println!("stopped watching");
            return Ok(ExitCode::SUCCESS);
        }
        if generations::confirmed(false, "keep what runs as a generation?")? {
            self.machine.keep()?;
        } else {
            self.machine.end()?;
        }
        Ok(ExitCode::SUCCESS)
    }
}

/// When what `plan` changes takes effect, when that's later than now.
fn effect(plan: &Plan) -> String {
    plan.tier()
        .and_then(generations::full_effect)
        .map(|note| format!("; {note}"))
        .unwrap_or_default()
}

/// What changes when a file under `config` is saved: each file's path, inode, size and times,
/// leaving out version control's directories. The lock is in it: one `wrath update` moved is a
/// save like any other, and one a save wrote only makes the next look evaluate once more.
fn fingerprint(config: &Path) -> Vec<(String, [i64; 6])> {
    let mut seen = Vec::new();
    let mut pending = vec![config.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                if name != ".jj" && name != ".git" {
                    pending.push(entry.path());
                }
            } else {
                let path = entry.path().to_string_lossy().into_owned();
                let stamp = [
                    meta.ino() as i64,
                    meta.len() as i64,
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                ];
                seen.push((path, stamp));
            }
        }
    }
    seen.sort();
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_looks_at_the_configuration_its_modules_and_its_sources_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (config, modules) = (dir.path().join("box"), dir.path().join("modules"));
        std::fs::create_dir_all(&config).unwrap();
        let mut lock = wrath_model::Lock::default();
        for (name, url) in [
            ("shared", "path:../shared"),
            ("grapes", "github:wrath-os/grapes"),
        ] {
            let source = wrath_model::Source {
                url: url.to_owned(),
                ..Default::default()
            };
            lock.sources.insert(name.to_owned(), source);
        }
        std::fs::write(config.join(crate::LOCK_FILE), lock.to_toml()).unwrap();
        let mut expected = vec![config.clone(), modules.clone(), config.join("../shared")];
        expected.sort();
        assert_eq!(watched(&config, &modules), expected);
    }

    #[test]
    fn a_save_changes_the_fingerprint_and_history_doesnt() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path();
        std::fs::write(config.join("system.toml"), "[system]\n").unwrap();
        std::fs::create_dir_all(config.join(".jj/repo")).unwrap();
        let before = fingerprint(config);
        std::fs::write(config.join(".jj/repo/op"), "x").unwrap();
        assert_eq!(fingerprint(config), before);
        std::fs::write(config.join(crate::LOCK_FILE), "version = 4\n").unwrap();
        let locked = fingerprint(config);
        assert_ne!(locked, before);
        // Replaced by a file of the same size, as an editor saving through a new file does.
        std::fs::write(config.join("new"), "[system]\n").unwrap();
        std::fs::rename(config.join("new"), config.join("system.toml")).unwrap();
        assert_ne!(fingerprint(config), locked);
        let before = fingerprint(config);
        std::fs::create_dir_all(config.join("wezterm")).unwrap();
        std::fs::write(config.join("wezterm/wezterm.lua"), "return {}\n").unwrap();
        assert_ne!(fingerprint(config), before);
    }
}
