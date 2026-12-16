//! Telling programs already running in a user's session that a file they read changed, as each
//! file's module says (`ctx.file(..., reload = ...)`): a command run in the session through the
//! user's service manager, or a signal to their processes by name.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use wrath_eval::{Reload, home_path};
use wrath_model::Model;

/// The commands and signals that tell `user`'s running programs about the files in their home
/// that changed from `before` to `after`, each once.
pub fn due(before: &Model, after: &Model, user: &str) -> BTreeSet<Due> {
    let (Some(old), Some(new)) = (before.homes.get(user), after.homes.get(user)) else {
        return BTreeSet::new();
    };
    new.files
        .iter()
        .filter(|(path, file)| old.files.get(*path).is_some_and(|was| was != *file))
        .filter_map(|(path, _)| after.reloads.get(&home_path(user, path)))
        .filter_map(|reload| match reload {
            Reload::Watched => None,
            Reload::Command(command) => Some(Due::Command(command.clone())),
            Reload::Signal { signal, program } => Some(Due::Signal {
                signal: signal.clone(),
                program: program.clone(),
            }),
        })
        .collect()
}

/// What a switch from `before` to `after` says of `user`'s files that changed when files the
/// program keeps of its own, there under `home`, go over them, as a module's `overridden_by` says.
pub fn overridden(before: &Model, after: &Model, user: &str, home: &Path) -> Vec<String> {
    let Some(new) = after.homes.get(user) else {
        return Vec::new();
    };
    let old = before.homes.get(user);
    let files = new.files.iter().filter_map(|(path, file)| {
        let was = old.and_then(|old| old.files.get(path));
        (was != Some(file)).then_some(path)
    });
    let templates = new.templates.iter().filter_map(|(path, template)| {
        let was = old.and_then(|old| old.templates.get(path));
        (was != Some(template)).then_some(path)
    });
    files
        .chain(templates)
        .filter_map(|path| {
            let overridden = after.overridden.get(&home_path(user, path))?;
            let there: Vec<&str> = (overridden.by.iter())
                .filter(|by| fs::symlink_metadata(home.join(&by[2..])).is_ok())
                .map(String::as_str)
                .collect();
            if there.is_empty() {
                return None;
            }
            let verb = if there.len() == 1 {
                "overrides"
            } else {
                "override"
            };
            let mut note = format!(
                "{user}'s {path} changed, but {} {verb} it",
                there.join(" and ")
            );
            if let Some(hint) = &overridden.hint {
                note.push_str(&format!(": {hint}"));
            }
            Some(note)
        })
        .collect()
}

/// [`overridden`] for every user with a home in `after`, by where `/etc/passwd` under `root`
/// says their home is.
pub fn overridden_in_homes(root: &Path, before: &Model, after: &Model) -> Vec<String> {
    crate::homes::passwd_homes(root)
        .into_iter()
        .filter(|(user, _)| after.homes.contains_key(user))
        .flat_map(|(user, home)| {
            let home = root.join(home.trim_start_matches('/'));
            overridden(before, after, &user, &home)
        })
        .collect()
}

/// A command to run or a signal to send.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Due {
    Command(Vec<String>),
    Signal { signal: String, program: String },
}

/// Runs or sends what's `due` in the session of `user`, whose uid is `uid`. As root, a command
/// goes through the user's service manager by `--machine`; as the user, through their own.
/// A program that isn't running gets nothing, and reads the file when it starts. Returns what
/// couldn't be done, to warn of.
pub fn tell(user: &str, uid: u32, due: &BTreeSet<Due>, as_root: bool) -> Vec<String> {
    let mut failed = Vec::new();
    for due in due {
        match due {
            Due::Command(command) => {
                let mut run = Command::new("systemd-run");
                run.arg("--user");
                if as_root {
                    run.args(["--machine", &format!("{user}@")]);
                }
                run.args(["--no-block", "--quiet", "--collect", "--"])
                    .args(command);
                if !run.output().is_ok_and(|out| out.status.success()) {
                    failed.push(format!("couldn't run `{}`", command.join(" ")));
                }
            }
            Due::Signal { signal, program } => {
                if let Err(e) = signal_programs(uid, program, signal) {
                    failed.push(format!("couldn't send SIG{signal} to {program}: {e}"));
                }
            }
        }
    }
    failed
}

/// Sends `signal` to every process of `uid` named `program`, as the kernel names it: its first
/// 15 bytes.
fn signal_programs(uid: u32, program: &str, signal: &str) -> Result<(), String> {
    use rustix::process::{Pid, Signal, kill_process};
    let signal = match signal {
        "HUP" => Signal::HUP,
        "USR1" => Signal::USR1,
        "USR2" => Signal::USR2,
        other => return Err(format!("SIG{other} isn't a signal programs reload on")),
    };
    let name = &program.as_bytes()[..program.len().min(15)];
    let entries = fs::read_dir("/proc").map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        let named = fs::read(dir.join("comm")).is_ok_and(|comm| comm.trim_ascii_end() == name);
        if !named || owner(&dir) != Some(uid) {
            continue;
        }
        // A process that ended since it was listed is fine to miss.
        if let Some(pid) = Pid::from_raw(pid) {
            let _ = kill_process(pid, signal);
        }
    }
    Ok(())
}

/// The real uid a process in `/proc/PID` runs as.
fn owner(dir: &std::path::Path) -> Option<u32> {
    let status = fs::read_to_string(dir.join("status")).ok()?;
    let line = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
    line.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wrath_model::File;

    fn desktop(text: &str) -> Model {
        let mut model = Model::default();
        let home = model.homes.entry("john".into()).or_default();
        for path in [
            "mako/config",
            "mako/extra",
            "hx/config.toml",
            "niri/config.kdl",
        ] {
            let file = File {
                text: text.into(),
                mode: 0o644,
            };
            home.files.insert(format!("~/.config/{path}"), file);
        }
        let makoctl = Reload::Command(vec!["makoctl".into(), "reload".into()]);
        model.reloads.extend([
            ("~john/.config/mako/config".into(), makoctl.clone()),
            ("~john/.config/mako/extra".into(), makoctl),
            ("~john/.config/niri/config.kdl".into(), Reload::Watched),
            (
                "~john/.config/hx/config.toml".into(),
                Reload::Signal {
                    signal: "USR1".into(),
                    program: "hx".into(),
                },
            ),
        ]);
        model
    }

    #[test]
    fn a_changed_file_tells_its_program_once_and_a_watched_one_needs_nothing() {
        let due = due(&desktop("a"), &desktop("b"), "john");

        assert_eq!(
            due,
            BTreeSet::from([
                Due::Command(vec!["makoctl".into(), "reload".into()]),
                Due::Signal {
                    signal: "USR1".into(),
                    program: "hx".into()
                },
            ])
        );
    }

    #[test]
    fn nothing_is_due_for_files_unchanged_new_or_in_another_home() {
        assert!(due(&desktop("a"), &desktop("a"), "john").is_empty());
        assert!(due(&Model::default(), &desktop("a"), "john").is_empty());
        assert!(due(&desktop("a"), &desktop("b"), "ann").is_empty());
    }

    fn noctalia(text: &str, hint: Option<&str>) -> Model {
        let mut model = Model::default();
        let home = model.homes.entry("john".into()).or_default();
        let file = File {
            text: text.into(),
            mode: 0o644,
        };
        home.files
            .insert("~/.config/noctalia/config.toml".into(), file);
        let over = wrath_eval::Overridden {
            by: vec![
                "~/.local/state/noctalia/settings.toml".into(),
                "~/.local/state/noctalia/more.toml".into(),
            ],
            hint: hint.map(str::to_owned),
        };
        model
            .overridden
            .insert("~john/.config/noctalia/config.toml".into(), over);
        model
    }

    #[test]
    fn a_changed_file_says_what_goes_over_it_only_when_that_is_there() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home/john");
        let hint = Some("`noctalia config export merged` shows it");
        let (before, after) = (noctalia("a", hint), noctalia("b", hint));
        assert!(
            overridden(&before, &after, "john", &home).is_empty(),
            "nothing there"
        );

        fs::create_dir_all(home.join(".local/state/noctalia")).unwrap();
        fs::write(home.join(".local/state/noctalia/settings.toml"), "").unwrap();
        let said = "john's ~/.config/noctalia/config.toml changed, but \
                    ~/.local/state/noctalia/settings.toml overrides it: \
                    `noctalia config export merged` shows it";
        assert_eq!(overridden(&before, &after, "john", &home), [said]);
        assert!(
            overridden(&after, &after, "john", &home).is_empty(),
            "unchanged"
        );
        let first = overridden(&Model::default(), &after, "john", &home);
        assert_eq!(first, [said], "new to the home");
        assert!(
            overridden(&before, &after, "jane", &home).is_empty(),
            "no home"
        );

        let plain = overridden(&noctalia("a", None), &noctalia("b", None), "john", &home);
        assert_eq!(
            plain,
            ["john's ~/.config/noctalia/config.toml changed, but \
              ~/.local/state/noctalia/settings.toml overrides it"]
        );

        fs::write(home.join(".local/state/noctalia/more.toml"), "").unwrap();
        let both = overridden(&noctalia("a", None), &noctalia("b", None), "john", &home);
        assert_eq!(
            both,
            ["john's ~/.config/noctalia/config.toml changed, but \
              ~/.local/state/noctalia/settings.toml and ~/.local/state/noctalia/more.toml \
              override it"]
        );

        fs::create_dir_all(root.path().join("etc")).unwrap();
        let passwd = "root:x:0:0::/root:/bin/sh\njohn:x:1000:100::/home/john:/bin/sh\n";
        fs::write(root.path().join("etc/passwd"), passwd).unwrap();
        let homes = overridden_in_homes(root.path(), &noctalia("a", None), &noctalia("b", None));
        assert_eq!(homes, both);
    }
}

#[cfg(test)]
mod signals {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    fn a_signal_reaches_the_users_processes_by_their_name() {
        let dir = tempfile::tempdir().unwrap();
        // A script, which the kernel names its process after, with a name nothing else on the
        // machine has, so only it gets the signal.
        let program = dir.path().join("wrath-reloadt");
        let sh = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v sh"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        fs::write(&program, format!("#!{}\nsleep 30\n", sh.trim())).unwrap();
        fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let mut child = Command::new(&program).spawn().unwrap();
        let uid = rustix::process::getuid().as_raw();
        // It takes a moment for the new process to have its name.
        for _ in 0..50 {
            let comm = fs::read_to_string(format!("/proc/{}/comm", child.id())).unwrap();
            if comm.trim() == "wrath-reloadt" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        signal_programs(uid, "wrath-reloadt", "USR1").unwrap();

        // The shell doesn't handle SIGUSR1, so it ends by it.
        assert_eq!(
            child.wait().unwrap().signal(),
            Some(rustix::process::Signal::USR1.as_raw())
        );
        assert!(signal_programs(uid, "wrath-reloadt", "KILL").is_err());
    }
}
