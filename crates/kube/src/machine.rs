//! A machine reached from a person's own, through `wrath --host NAME agent`: wrath reaches it once,
//! through starmole or over SSH, asking for a password at most once, and passes each request on to
//! the machine's agent.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

pub struct Machine {
    name: String,
    relay: RefCell<Relay>,
}

struct Relay {
    child: Child,
    /// Closed when the machine is dropped, which ends the relay.
    requests: Option<ChildStdin>,
    replies: BufReader<ChildStdout>,
    /// Whether wrath reached the machine: it said something back.
    answered: bool,
}

impl Machine {
    /// `name`, reached as `wrath --host NAME` reaches it. Whatever goes wrong on the way is said on
    /// the terminal.
    pub fn new(name: &str) -> Result<Self, String> {
        Self::start(&wrath(), name, Stdio::inherit())
    }

    /// `name`, reached without saying what goes wrong, for asking machines nobody named.
    pub fn quietly(name: &str) -> Result<Self, String> {
        Self::start(&wrath(), name, Stdio::null())
    }

    fn start(wrath: &OsStr, name: &str, errors: Stdio) -> Result<Self, String> {
        let mut child = Command::new(wrath)
            .args(["--host", name, "agent"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(errors)
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", wrath.to_string_lossy()))?;
        let requests = child.stdin.take();
        let replies = BufReader::new(child.stdout.take().expect("piped"));
        Ok(Self {
            name: name.to_owned(),
            relay: RefCell::new(Relay {
                child,
                requests,
                replies,
                answered: false,
            }),
        })
    }

    /// The machine as it was named, for a command that names it again.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Runs the Kubernetes module's command `args` on the machine and returns what it prints.
    /// What it says of errors goes to the terminal.
    pub fn kube(&self, args: &[&str]) -> Result<String, String> {
        let mut said = String::new();
        self.command(args, |line| {
            said.push_str(line);
            said.push('\n');
        })?;
        Ok(said)
    }

    /// Runs the Kubernetes module's command `args` on the machine, printing what it says as it
    /// says it.
    pub fn show(&self, args: &[&str]) -> Result<(), String> {
        self.command(args, |line| println!("{line}"))
    }

    fn command(&self, args: &[&str], mut out: impl FnMut(&str)) -> Result<(), String> {
        let words: Vec<&str> = std::iter::once("kube")
            .chain(args.iter().copied())
            .collect();
        let mut relay = self.relay.borrow_mut();
        // wrath said why already, unless asked to be quiet.
        let lost = |answered| {
            if answered {
                format!("wrath lost the way to {}", self.name)
            } else {
                format!("wrath couldn't reach {}", self.name)
            }
        };
        let request = json!({ "verb": "command", "words": words });
        let answered = relay.answered;
        let requests = relay.requests.as_mut().ok_or_else(|| lost(answered))?;
        writeln!(requests, "{request}")
            .and_then(|()| requests.flush())
            .map_err(|_| lost(answered))?;
        let mut line = String::new();
        loop {
            line.clear();
            let read = relay.replies.read_line(&mut line);
            if read.map_or(true, |read| read == 0) {
                return Err(lost(relay.answered));
            }
            relay.answered = true;
            let reply: Value = serde_json::from_str(&line)
                .map_err(|e| format!("{}: wrath said something unexpected: {e}", self.name))?;
            if let Some(exit) = reply["exit"].as_i64() {
                return match (exit, reply["error"].as_str()) {
                    (0, _) => Ok(()),
                    (_, Some(error)) => Err(error.to_owned()),
                    (_, None) => Err(format!("`kube {}` on {} failed", args[0], self.name)),
                };
            }
            if let Some(said) = reply["out"].as_str() {
                out(said);
            } else if let Some(said) = reply["err"].as_str() {
                eprintln!("{said}");
            }
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let relay = self.relay.get_mut();
        drop(relay.requests.take());
        let _ = relay.child.wait();
    }
}

/// The wrath that started this, or else the one on the `PATH`.
fn wrath() -> OsString {
    std::env::var_os("WRATH").unwrap_or_else(|| OsString::from("wrath"))
}

/// Whether starmole here reaches `name` and it offers the wrath agent, so asking it can't end in
/// SSH asking for a password.
pub fn offers_agent(name: &str) -> bool {
    let listed = Command::new("starmole")
        .args(["services", name, "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Some(listed) = listed.ok().filter(|listed| listed.status.success()) else {
        return false;
    };
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap_or_default();
    let mut services = listed["services"].as_array().into_iter().flatten();
    services.any(|service| service == "wrath")
}

/// The machines of the network starmole is in, when it's here and running.
pub fn starmole_peers() -> Vec<String> {
    let listed = Command::new("starmole")
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let status: Value = match listed {
        Ok(listed) if listed.status.success() => {
            serde_json::from_slice(&listed.stdout).unwrap_or_default()
        }
        _ => return Vec::new(),
    };
    let peers = status["peers"].as_array().into_iter().flatten();
    peers
        .filter_map(|peer| peer["name"].as_str())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_command_returns_what_it_printed_or_why_it_failed() {
        let dir = tempfile::tempdir().unwrap();
        let wrath = dir.path().join("wrath");
        // Stands in for `wrath --host NAME agent`, logging what it was asked.
        let relay = r#"#!/bin/sh
echo "$*" > "$0.args"
while read -r request; do
  echo "$request" >> "$0.asked"
  case "$request" in
    *status*) echo '{"out":"well"}'; echo '{"out":"all of it"}'; echo '{"exit":0}' ;;
    *leave*) echo '{"exit":1,"error":"m1: it is the last control plane"}' ;;
    *) echo '{"exit":2}' ;;
  esac
done
"#;
        std::fs::write(&wrath, relay).unwrap();
        std::fs::set_permissions(&wrath, std::fs::Permissions::from_mode(0o755)).unwrap();
        let machine = Machine::start(wrath.as_os_str(), "m1", Stdio::null()).unwrap();
        assert_eq!(machine.kube(&["status"]).unwrap(), "well\nall of it\n");
        assert_eq!(
            machine.kube(&["leave"]),
            Err("m1: it is the last control plane".into())
        );
        assert_eq!(
            machine.kube(&["health"]),
            Err("`kube health` on m1 failed".into())
        );
        drop(machine);
        let read = |end: &str| std::fs::read_to_string(dir.path().join(end)).unwrap();
        assert_eq!(read("wrath.args"), "--host m1 agent\n");
        assert_eq!(
            read("wrath.asked").lines().next(),
            Some(r#"{"verb":"command","words":["kube","status"]}"#)
        );
    }
}
