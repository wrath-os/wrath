//! Remembers how a fleet's machines and clusters have been (decision 0074). `wrath machines` asks
//! them and says what counts as well; this runs it every so often from a timer, notes what changed
//! since the time before, and shows both.

#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests lose no power")
)]

mod changes;
mod history;
mod page;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::changes::{Asked, Known, compare};
use crate::history::History;

/// The version of what `--json` prints, as wrath counts it: fields may be added within one.
const FORMAT: u32 = 1;

/// After how many minutes without asking they're said to be old.
const STALE: i64 = 5;

#[derive(Parser)]
#[command(name = "wrath fleet")]
struct Cli {
    /// Where what changed is kept
    #[arg(long, default_value = "/var/lib/wrath-fleet/history.db", hide = true)]
    history: PathBuf,
    /// Where the last answers are kept, until the next boot
    #[arg(long, default_value = "/run/wrath-fleet/now.json", hide = true)]
    now: PathBuf,
    #[command(subcommand)]
    verb: Verb,
}

#[derive(Subcommand)]
enum Verb {
    /// Ask every machine how it is and keep what changed, as the timer does
    Ask {
        /// The wrath that asks them
        #[arg(long, default_value = "wrath")]
        wrath: PathBuf,
    },
    /// Show how every machine and cluster is, and since when
    Status {
        /// Print it as data
        #[arg(long)]
        json: bool,
    },
    /// Show what happened, the newest last
    Changes {
        /// Only that of this machine or cluster
        name: Option<String>,
        /// The most to show
        #[arg(long, default_value_t = 50)]
        last: u32,
        /// Print it as data
        #[arg(long)]
        json: bool,
    },
    /// Answer a browser on the connection systemd opened, as the page's socket does
    #[command(hide = true)]
    Page,
}

/// What was found the last time the machines were asked.
#[derive(Default, Serialize, Deserialize)]
struct Now {
    /// When, in seconds since 1970.
    at: i64,
    /// Why they couldn't be asked, when they couldn't.
    error: Option<String>,
    /// The last change the history had by then.
    last: i64,
    known: Vec<Known>,
}

impl Now {
    /// What `file` holds, or `None` before the first time since the boot.
    fn read(file: &Path) -> Result<Option<Self>, String> {
        match std::fs::read(file) {
            Ok(text) => Ok(serde_json::from_slice(&text).ok()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", file.display())),
        }
    }

    fn write(&self, file: &Path) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        wrath_whole::write(file, text).map_err(|e| format!("{}: {e}", file.display()))
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let done = match &cli.verb {
        Verb::Ask { wrath } => ask(&cli.history, &cli.now, wrath),
        Verb::Status { json } => status(&cli.now, *json),
        Verb::Changes { name, last, json } => changes(&cli.history, name.as_deref(), *last, *json),
        Verb::Page => page::serve(
            std::io::stdin().lock(),
            std::io::stdout().lock(),
            &cli.history,
            &cli.now,
            seconds_now(),
        ),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}

fn seconds_now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    })
}

/// Has `wrath` ask the machines, and keeps what changed in `history` and how they are in `now`.
fn ask(history: &Path, now: &Path, wrath: &Path) -> Result<(), String> {
    let mut history = History::open(history)?;
    let at = seconds_now();
    // The history has them after a reboot, when nobody has asked yet, and when it kept changes that
    // the last round then failed to write down here.
    let known = match Now::read(now)? {
        Some(before) if before.last == history.last()? => before.known,
        _ => history.known()?,
    };
    let asked = match asked(wrath).and_then(|answer| Asked::parse(&answer)) {
        Ok(asked) => asked,
        // Nobody was asked, so nothing is known to have changed.
        Err(why) => {
            Now {
                at,
                error: Some(why.clone()),
                last: history.last()?,
                known,
            }
            .write(now)?;
            return Err(why);
        }
    };
    let (known, changed) = compare(known, asked, at);
    history.keep(&known, &changed, at)?;
    for change in &changed {
        say(&format!("{}: {}", change.whose(), change.said()));
    }
    Now {
        at,
        error: None,
        last: history.last()?,
        known,
    }
    .write(now)
}

/// What `wrath machines --json` prints. The service has no key for SSH, so only starmole's
/// machines are asked.
fn asked(wrath: &Path) -> Result<Vec<u8>, String> {
    let asked = Command::new(wrath)
        .args(["machines", "--json"])
        .env("WRATH_SSH", "none")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", wrath.display()))?;
    if asked.status.success() {
        return Ok(asked.stdout);
    }
    let said = String::from_utf8_lossy(&asked.stderr);
    let why = said.lines().rfind(|line| !line.trim().is_empty());
    let why = why.unwrap_or("`wrath machines` failed");
    Err(why.trim_start_matches("error: ").to_owned())
}

/// Why `now` may not be how they are at `at`, when that is so.
fn stale(now: &Now, at: i64) -> Option<String> {
    let minutes = (at - now.at) / 60;
    if let Some(why) = &now.error {
        Some(format!(
            "the machines couldn't be asked, so this is from before: {why}"
        ))
    } else if minutes >= STALE {
        Some(format!(
            "they were last asked {minutes} minutes ago; `systemctl status wrath-fleet` may say why"
        ))
    } else {
        None
    }
}

fn status(now: &Path, as_json: bool) -> Result<(), String> {
    let now = Now::read(now)?.ok_or(
        "nobody has asked the machines since this one started; `wrath-fleet.timer` does it",
    )?;
    if as_json {
        return print(&json!({
            "format": FORMAT,
            "at": now.at,
            "error": now.error,
            "machines": now.known.iter().filter(|known| !known.cluster).collect::<Vec<_>>(),
            "clusters": now.known.iter().filter(|known| known.cluster).collect::<Vec<_>>(),
        }));
    }
    if let Some(why) = stale(&now, seconds_now()) {
        say(&format!("{why}\n"));
    }
    say(changes::table(&now.known, seconds_now()).trim_end());
    Ok(())
}

fn changes(history: &Path, name: Option<&str>, last: u32, as_json: bool) -> Result<(), String> {
    let changes = History::read(history)?.changes(name, last)?;
    if as_json {
        return print(&json!({ "format": FORMAT, "changes": changes }));
    }
    if changes.is_empty() {
        say("nothing yet");
    }
    let widths = changes.iter().map(|change| change.whose().chars().count());
    let width = widths.max().unwrap_or(0);
    for change in &changes {
        let (when, whose, said) = (&change.when, change.whose(), change.said());
        say(&format!("{when}  {whose:width$}  {said}"));
    }
    Ok(())
}

fn print(value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    say(&text);
    Ok(())
}

/// Prints `text`, without what a terminal may act on: root reads what the service kept, which it
/// has from the machines.
fn say(text: &str) {
    let plain = |c: char| if c.is_control() && c != '\n' { ' ' } else { c };
    println!("{}", text.chars().map(plain).collect::<String>());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_change_is_kept_once_even_when_the_round_that_kept_it_was_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let (db, now, wrath, answer) = (at("db"), at("now"), at("wrath"), at("answer"));
        fs::write(&wrath, format!("#!/bin/sh\ncat {}\n", answer.display())).unwrap();
        fs::set_permissions(&wrath, fs::Permissions::from_mode(0o755)).unwrap();
        let says = |how: &str| {
            let machine = json!({ "name": "n1", "how": how, "message": "a.service failed" });
            let said = json!({ "machines": [machine], "clusters": [] });
            fs::write(&answer, said.to_string()).unwrap();
            ask(&db, &now, &wrath)
        };
        let kept = || -> Vec<String> {
            let changes = History::read(&db).unwrap().changes(None, 50).unwrap();
            changes.into_iter().map(|change| change.what).collect()
        };
        says("well").unwrap();
        let before = fs::read(&now).unwrap();
        says("unwell").unwrap();
        fs::write(&now, before).unwrap();
        says("unwell").unwrap();
        assert_eq!(kept(), ["new", "unwell"]);

        // A round that can't ask leaves it all as it was, and says so.
        fs::write(&wrath, "#!/bin/sh\necho 'error: no starmole' >&2\nexit 1\n").unwrap();
        assert_eq!(ask(&db, &now, &wrath), Err("no starmole".into()));
        let now = Now::read(&now).unwrap().unwrap();
        assert_eq!(
            (now.error.as_deref(), now.known.len()),
            (Some("no starmole"), 1)
        );
        assert_eq!(kept().len(), 2);
    }
}
