//! Guards: what modules run before and after a switch that disrupts what they're for, such as
//! moving pods off a node. The new system's are asked, as it knows best what it needs.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use wrath_model::{Activation, Guard};

/// What a guard exits with when it's too early to go on. An automatic upgrade that waits for one
/// exits with it too, which is what has its unit try again.
pub const NOT_YET: u8 = 75;

/// How long until a guard that said to wait is asked again, when someone is watching.
const AGAIN: Duration = Duration::from_secs(10);

static SKIPPED: OnceLock<()> = OnceLock::new();

/// Has this command ask no guards, as `--no-guards` says.
pub fn skip() {
    let _ = SKIPPED.set(());
}

/// Whether this command asks no guards.
pub fn skipped() -> bool {
    SKIPPED.get().is_some()
}

/// What's about to happen to the machine.
#[derive(Debug, Clone, Copy)]
pub enum Disruption<'a> {
    /// The units a switch stops and restarts.
    Switch(&'a Activation),
    Reboot,
}

impl Disruption<'_> {
    /// The units of `guard` it disrupts, or `None` when it's none of the guard's business.
    fn of(self, guard: &Guard) -> Option<Vec<&str>> {
        let units = guard.units.iter().map(String::as_str);
        match self {
            Self::Reboot => Some(units.collect()),
            Self::Switch(activation) => {
                let hit = |unit: &&str| {
                    activation.stop.contains(*unit) || activation.restart.contains(*unit)
                };
                let units: Vec<&str> = units.filter(hit).collect();
                (!units.is_empty()).then_some(units)
            }
        }
    }
}

/// What the guards of a system say.
#[derive(Debug)]
pub enum Answer {
    Go(Passed),
    /// Not yet, and why.
    Wait(String),
}

/// The guards that let a switch go on, whose `after` is still to run.
#[derive(Debug)]
pub struct Passed {
    system: PathBuf,
    after: Vec<String>,
}

impl Passed {
    /// Runs what the guards have to do after a switch that ended as `switched`. One that failed
    /// may have disrupted what they're for too, so it's the same for that.
    pub fn after<T>(self, switched: Result<T, String>) -> Result<T, String> {
        match (switched, self.run_after()) {
            (Ok(done), after) => after.map(|()| done),
            (Err(failed), Ok(())) => Err(failed),
            (Err(failed), Err(after)) => Err(format!("{failed}\n{after}")),
        }
    }

    fn run_after(&self) -> Result<(), String> {
        let mut failed = Vec::new();
        for name in &self.after {
            let (code, said) = run(&self.system, name, &[]);
            if code != Some(0) {
                failed.push(format!("`wrath {name}` failed{}", because(&said)));
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join("\n"))
        }
    }
}

/// Asks the guards of `system`, built and not yet switched to, whether `disruption` can go ahead.
/// When one says no or not yet, those that said yes before it run their `after`.
pub fn ask(system: &Path, disruption: Disruption) -> Result<Answer, String> {
    let mut passed = Passed {
        system: system.to_owned(),
        after: Vec::new(),
    };
    if skipped() {
        return Ok(Answer::Go(passed));
    }
    let model = crate::activate::model_of(system)?;
    for (module, guard) in &model.guards {
        let Some(units) = disruption.of(guard) else {
            continue;
        };
        let reboot = matches!(disruption, Disruption::Reboot);
        let env = [
            ("WRATH_SYSTEM", system.to_string_lossy().into_owned()),
            ("WRATH_UNITS", units.join(" ")),
            ("WRATH_REBOOT", if reboot { "yes" } else { "" }.to_owned()),
        ];
        let (code, said) = run(system, &guard.before, &env);
        if code == Some(0) {
            passed.after.extend(guard.after.clone());
            continue;
        }
        if let Err(message) = passed.run_after() {
            crate::style::error(&message);
        }
        if code == Some(i32::from(NOT_YET)) {
            let said = if said.is_empty() {
                format!("the `{module}` module isn't ready")
            } else {
                said
            };
            return Ok(Answer::Wait(said));
        }
        return Err(format!(
            "the `{module}` module stopped it{}; nothing was switched",
            because(&said)
        ));
    }
    Ok(Answer::Go(passed))
}

/// As [`ask`], asking again until no guard says to wait, and saying why each time that changes.
pub fn wait(system: &Path, disruption: Disruption) -> Result<Passed, String> {
    let mut told = String::new();
    loop {
        match ask(system, disruption)? {
            Answer::Go(passed) => return Ok(passed),
            Answer::Wait(why) => {
                if why != told {
                    println!("waiting: {why}");
                    told = why;
                }
                std::thread::sleep(AGAIN);
            }
        }
    }
}

fn because(said: &str) -> String {
    if said.is_empty() {
        String::new()
    } else {
        format!(": {said}")
    }
}

/// Runs the command `name` of `system` with `env`. Gives how it exited and the last line it
/// printed, or nothing and why when it couldn't run; what it writes to stderr shows as it's
/// written.
pub(crate) fn run(system: &Path, name: &str, env: &[(&str, String)]) -> (Option<i32>, String) {
    try_run(system, name, env).unwrap_or_else(|why| (None, why))
}

fn try_run(
    system: &Path,
    name: &str,
    env: &[(&str, String)],
) -> Result<(Option<i32>, String), String> {
    let listed = crate::commands::listed(system)?;
    let command = listed
        .get(name)
        .ok_or_else(|| format!("{} has no command `{name}`", system.display()))?;
    let output = command
        .to_run(system)
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot run `wrath {name}`: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let last = text.lines().rev().find(|line| !line.trim().is_empty());
    let said = last.unwrap_or_default().trim().to_owned();
    Ok((output.status.code(), said))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;
    use wrath_model::Model;

    /// A system with a guard per module in `guards`: its name, the units it's for, and what its
    /// `before` does. Each command also adds a line to `log`.
    fn system(guards: &[(&str, &str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let etc = dir.path().join("etc/wrath");
        std::fs::create_dir_all(&etc).unwrap();
        let log = dir.path().join("log");
        let mut model = Model::default();
        let mut listed = serde_json::Map::new();
        for (module, unit, before) in guards {
            for (when, body) in [("before", *before), ("after", "")] {
                let file = format!("etc/wrath/{module}-{when}");
                let text = format!(
                    "#!/bin/sh\necho \"{module} {when} $WRATH_UNITS $WRATH_REBOOT\" >> {}\n{body}\n",
                    log.display()
                );
                let path = dir.path().join(&file);
                std::fs::write(&path, text).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                listed.insert(
                    format!("{module} {when}"),
                    serde_json::json!({ "run": file, "path": "", "input": "" }),
                );
            }
            let guard = Guard {
                units: BTreeSet::from([(*unit).to_owned()]),
                before: format!("{module} before"),
                after: Some(format!("{module} after")),
            };
            model.guards.insert((*module).to_owned(), guard);
        }
        std::fs::write(etc.join("model.json"), model.canonical()).unwrap();
        let listed = serde_json::Value::Object(listed).to_string();
        std::fs::write(etc.join("commands.json"), listed).unwrap();
        dir
    }

    fn log(system: &tempfile::TempDir) -> Vec<String> {
        let text = std::fs::read_to_string(system.path().join("log")).unwrap_or_default();
        text.lines().map(|line| line.trim().to_owned()).collect()
    }

    fn restarts(unit: &str) -> Activation {
        Activation {
            restart: BTreeSet::from([unit.to_owned()]),
            ..Activation::default()
        }
    }

    #[test]
    fn only_guards_of_what_a_switch_disrupts_are_asked_and_a_reboot_asks_all() {
        let guards = [("db", "db.service", ""), ("kube", "kubelet.service", "")];
        let here = system(&guards);
        let activation = restarts("kubelet.service");
        let answer = ask(here.path(), Disruption::Switch(&activation)).unwrap();
        let Answer::Go(passed) = answer else {
            panic!("{answer:?}");
        };
        assert_eq!(log(&here), ["kube before kubelet.service"]);
        passed.after(Ok(())).unwrap();
        assert_eq!(log(&here)[1..], ["kube after"]);

        let here = system(&guards);
        let activation = Activation {
            start: BTreeSet::from(["kubelet.service".to_owned()]),
            ..Activation::default()
        };
        ask(here.path(), Disruption::Switch(&activation)).unwrap();
        assert!(log(&here).is_empty(), "starting disrupts nothing");
        ask(here.path(), Disruption::Reboot).unwrap();
        assert_eq!(
            log(&here),
            [
                "db before db.service yes",
                "kube before kubelet.service yes"
            ]
        );
    }

    #[test]
    fn a_guard_that_waits_or_says_no_says_why_and_undoes_those_before_it() {
        let here = system(&[
            ("db", "db.service", ""),
            ("kube", "kubelet.service", "echo cp2 is upgrading; exit 75"),
        ]);
        match ask(here.path(), Disruption::Reboot).unwrap() {
            Answer::Wait(why) => assert_eq!(why, "cp2 is upgrading"),
            Answer::Go(_) => panic!("went on"),
        }
        assert_eq!(log(&here).last().unwrap(), "db after");

        let here = system(&[("kube", "kubelet.service", "echo it skips 1.38; exit 1")]);
        let error = ask(here.path(), Disruption::Reboot).unwrap_err();
        assert_eq!(
            error,
            "the `kube` module stopped it: it skips 1.38; nothing was switched"
        );
        assert_eq!(log(&here).len(), 1, "its own `after` doesn't run");
    }

    #[test]
    fn a_switch_that_fails_still_runs_what_comes_after() {
        let here = system(&[("kube", "kubelet.service", "")]);
        let Answer::Go(passed) = ask(here.path(), Disruption::Reboot).unwrap() else {
            panic!("waited");
        };
        let failed = passed.after::<()>(Err("the boot partition is full".to_owned()));
        assert_eq!(failed.unwrap_err(), "the boot partition is full");
        assert_eq!(log(&here).last().unwrap(), "kube after");
    }

    #[test]
    fn a_guard_that_cannot_run_stops_the_switch_and_undoes_those_before_it() {
        let here = system(&[("db", "db.service", ""), ("kube", "kubelet.service", "")]);
        std::fs::remove_file(here.path().join("etc/wrath/kube-before")).unwrap();
        let error = ask(here.path(), Disruption::Reboot).unwrap_err();
        assert!(error.contains("cannot run `wrath kube before`"), "{error}");
        assert_eq!(log(&here).last().unwrap(), "db after");
    }

    #[test]
    fn a_system_without_guards_goes_on() {
        let here = system(&[]);
        let answer = ask(here.path(), Disruption::Reboot).unwrap();
        assert!(matches!(answer, Answer::Go(passed) if passed.after.is_empty()));
    }
}
