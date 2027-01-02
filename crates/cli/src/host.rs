//! `--host NAME`: building a configuration here and switching another machine to it, through the
//! machine's wrath agent. When the local starmole reaches `NAME` and it offers the agent, the
//! stream goes through starmole; otherwise `ssh NAME` starts the agent as root, through `sudo`
//! when the login isn't root's. Either way the machine needs nothing to build with: what it lacks
//! of the system is copied into its store first.

use std::cell::{Cell, RefCell, RefMut};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use wrath_build::process;
use wrath_build::store::{Lab, StorePath};
use wrath_model::Model;

use crate::activate::Unfinished;
use crate::agent::{Client, Ended, Said};
use crate::generations::{self, Switch};

/// How long an agent following an operation may say nothing before its stream counts as lost.
const SILENCE: Duration = Duration::from_secs(20);

/// How long a switch's caller tries to reach the agent again after losing it.
const REACHED_AGAIN: Duration = Duration::from_secs(120);

/// Where a system keeps its model, on the machine it runs on.
const RUNNING_MODEL: &str = "/run/system/etc/wrath/model.json";

/// The running system's wrath, which serves the agent over SSH.
pub const RUNNING_WRATH: &str = "/run/system/bin/wrath";

/// A machine, reached through its wrath agent the first time something asks it.
pub struct Remote {
    name: String,
    way: Way,
    /// Leaves out what copying and switching say as they go, as watching does, which says one
    /// line of its own.
    quiet: bool,
    /// Nobody answers for this machine alone, as when many are asked at once: nothing asks for a
    /// password or about a host key, and one that's off isn't waited for long.
    unattended: bool,
    /// The stream to the machine's agent, once it's open.
    agent: RefCell<Option<Reached>>,
}

/// How the machine's agent is reached.
enum Way {
    /// Through the local starmole, run as this command.
    Starmole(Vec<String>),
    Ssh(Ssh),
}

/// A machine reached with `ssh NAME`, so `~/.ssh/config` and the agent apply. `WRATH_SSH`
/// replaces `ssh`, with options, such as `ssh -p 2222`. The connections share one, so a password
/// or a new host key is asked for once.
struct Ssh {
    command: Vec<String>,
    shared: tempfile::TempDir,
    /// How root's agent starts, once found out.
    sudo: RefCell<Option<Sudo>>,
}

/// How the agent gets to run as root over SSH.
#[derive(Clone)]
enum Sudo {
    /// The login is root's.
    Root,
    /// sudo needs no password.
    NoPassword,
    /// sudo takes this password, asked for once.
    Password(String),
}

/// A stream to the machine's wrath agent.
struct Reached {
    client: Client<Box<dyn BufRead>, Box<dyn Write>>,
    /// What opened the stream, `ssh` or `starmole open --stdio`, which ends when the stream does.
    opened: Option<Child>,
    /// Whether the agent runs switches as operations, which say they're alive while they run.
    operations: bool,
}

impl Reached {
    /// Closes the stream when the agent has said nothing for [`SILENCE`], as when the switch
    /// restarted starmole on the machine and the stream never heard, so the call ends and the
    /// operation is followed again. Watches until what it returns is dropped.
    fn watch(&self) -> Option<Watch> {
        let pid = self.opened.as_ref().filter(|_| self.operations)?.id();
        let heard = self.client.heard();
        // A stream opened before others had their turn has been quiet since, which says nothing.
        if let Ok(mut heard) = heard.lock() {
            *heard = Instant::now();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let silent = heard.lock().map(|heard| heard.elapsed() > SILENCE);
                if silent.unwrap_or(false) && !stopped.load(Ordering::Relaxed) {
                    if let Some(pid) = rustix::process::Pid::from_raw(pid.cast_signed()) {
                        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
                    }
                    return;
                }
            }
        });
        Some(Watch(stop))
    }
}

impl Drop for Reached {
    fn drop(&mut self) {
        if let Some(opened) = &mut self.opened {
            let _ = opened.kill();
            let _ = opened.wait();
        }
    }
}

/// A watch on a stream, which ends when dropped.
struct Watch(Arc<AtomicBool>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The most bytes a machine may send of one kind.
const MOST_OF_A_KIND: u64 = 1 << 20;

impl Remote {
    pub fn new(name: &str) -> Result<Self, String> {
        let starmole = starmole();
        let way = match offers_agent(&starmole, name) {
            Ok(()) => {
                say_how(&format!("reaching {name} through starmole"));
                Way::Starmole(starmole)
            }
            Err(why) => {
                if let Some(why) = why {
                    say_how(&format!("reaching {name} over SSH: {why}"));
                }
                Way::Ssh(Ssh {
                    command: command_from("WRATH_SSH", "ssh"),
                    shared: tempfile::tempdir()
                        .map_err(|e| format!("cannot make a directory: {e}"))?,
                    sudo: RefCell::new(None),
                })
            }
        };
        Ok(Self {
            name: name.to_owned(),
            way,
            quiet: false,
            unattended: false,
            agent: RefCell::new(None),
        })
    }

    /// `name`, one of many asked at once: reached as [`Remote::new`] does, but asking nobody
    /// anything on the way. `WRATH_SSH=none` leaves SSH out of it, for a service that has no key.
    pub fn unattended(name: &str) -> Result<Self, String> {
        let mut remote = if std::env::var("WRATH_SSH").is_ok_and(|ssh| ssh == "none") {
            Self::through_starmole(name)?.quietly()
        } else {
            Self::new(name)?.quietly()
        };
        remote.unattended = true;
        if let Way::Ssh(ssh) = &mut remote.way {
            let options = ["BatchMode=yes", "ConnectTimeout=5", "ServerAliveInterval=5"];
            for option in options {
                ssh.command.extend(["-o".to_owned(), option.to_owned()]);
            }
        }
        Ok(remote)
    }

    /// `name`, reached only through starmole: a pending machine has no SSH to fall back on.
    pub fn through_starmole(name: &str) -> Result<Self, String> {
        let starmole = starmole();
        offers_agent(&starmole, name).map_err(|why| {
            let why = why.unwrap_or_else(|| "that's a name for SSH".to_owned());
            format!("{name} can't be reached through starmole: {why}")
        })?;
        Ok(Self {
            name: name.to_owned(),
            way: Way::Starmole(starmole),
            quiet: false,
            unattended: false,
            agent: RefCell::new(None),
        })
    }

    /// Opens the stream to the machine's agent now, if it isn't open, so sudo asks for its
    /// password while someone's there to answer.
    pub fn reach(&self) -> Result<(), String> {
        self.agent().map(drop)
    }

    /// The stream to the machine's agent, opened when it isn't yet.
    fn agent(&self) -> Result<RefMut<'_, Reached>, String> {
        if self.agent.borrow().is_none() {
            let reached = self.open()?;
            *self.agent.borrow_mut() = Some(reached);
        }
        Ok(RefMut::map(self.agent.borrow_mut(), |agent| {
            agent.as_mut().expect("opened above")
        }))
    }

    /// A new stream to the machine's agent, as the machine is reached.
    fn open(&self) -> Result<Reached, String> {
        // What goes wrong with one of many is said in its own line.
        let errors = if self.unattended {
            Stdio::null()
        } else {
            Stdio::inherit()
        };
        match &self.way {
            Way::Starmole(starmole) => {
                let mut command = Command::new(&starmole[0]);
                command.args(&starmole[1..]).args([
                    "open",
                    "--stdio",
                    &format!("{}/wrath", self.name),
                ]);
                command.stderr(errors);
                open_agent(command, &self.name, None)
            }
            Way::Ssh(ssh) => {
                let sudo = ssh.sudo(&self.name, self.unattended)?;
                let (start, password) = match &sudo {
                    Sudo::Root => ("", None),
                    Sudo::NoPassword => ("sudo -n ", None),
                    // Asked every time, so the password is never left for the agent to read.
                    Sudo::Password(password) => ("sudo -k -S -p '' ", Some(password.as_str())),
                };
                let mut command = ssh.command(&self.name);
                command.arg(format!("{start}{RUNNING_WRATH} agent --front root"));
                command.stderr(errors);
                open_agent(command, &self.name, password)
            }
        }
    }

    /// Sends `request` to the machine's agent, printing what it says unless quiet, and returns
    /// the data it sent back.
    fn call(&self, request: &Value) -> Result<Vec<Value>, String> {
        let mut data = Vec::new();
        let ended = self.agent()?.client.call(request, |said| match said {
            Said::Out(line) if !self.quiet => println!("{line}"),
            Said::Err(line) if !self.quiet => eprintln!("{line}"),
            Said::Out(_) | Said::Err(_) => {}
            Said::Data(value) => data.push(value),
        })?;
        self.ended(request["verb"].as_str().unwrap_or_default(), ended)?;
        Ok(data)
    }

    /// Runs `request`, a switch, as an operation on the machine and follows it to its end. When
    /// the stream to the agent breaks, as it does when the switch restarts starmole or the agent,
    /// it reaches the agent again and follows the operation on from what it already printed.
    fn operate(&self, mut request: Value, out: &mut dyn FnMut(&str)) -> Result<(), String> {
        // Not reaching it at all is no lost stream to wait for.
        self.reach()?;
        let verb = request["verb"].as_str().unwrap_or_default().to_owned();
        let id = crate::agent::operation::new_id();
        request["id"] = json!(id);
        let seen = Cell::new(0);
        let mut print = |said: Said| match said {
            Said::Out(line) => {
                seen.set(seen.get() + 1);
                out(&line);
            }
            Said::Err(line) if !self.quiet => eprintln!("{line}"),
            Said::Err(_) | Said::Data(_) => {}
        };
        let mut call = |request: &Value| {
            let mut agent = self.agent()?;
            let _watch = agent.watch();
            agent.client.call(request, &mut print)
        };
        let mut lost = match call(&request) {
            Ok(ended) => return self.ended(&verb, ended),
            Err(lost) => lost,
        };
        let doing = if verb == "command" { "ran" } else { "switched" };
        eprintln!(
            "lost {}'s agent while it {doing}; following it once it's back",
            self.name
        );
        let deadline = Instant::now() + REACHED_AGAIN;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(2));
            let Ok(reached) = self.open() else {
                continue;
            };
            *self.agent.borrow_mut() = Some(reached);
            let follow = json!({ "verb": "operation", "id": id, "skip": seen.get() });
            match call(&follow) {
                // Only those that take a while are operations, which can be followed again.
                Ok(Ended {
                    error: Some(why), ..
                }) if verb == "command" => {
                    return Err(format!(
                        "lost {}'s agent while it ran, so it may have finished or not: {why}",
                        self.name
                    ));
                }
                Ok(ended) => return self.ended(&verb, ended),
                Err(again) => lost = again,
            }
        }
        Err(format!(
            "lost {}'s agent while it {doing}, and couldn't reach it again: {lost}",
            self.name
        ))
    }

    fn ended(&self, verb: &str, ended: Ended) -> Result<(), String> {
        match (ended.exit, ended.error) {
            (_, Some(error)) => Err(format!("{}: {error}", self.name)),
            (0, None) => Ok(()),
            (_, None) => Err(format!("`{verb}` on {} failed", self.name)),
        }
    }

    /// What the machine's agent says the caller plans against.
    fn facts(&self) -> Result<Value, String> {
        let data = self.call(&json!({ "verb": "facts" }))?;
        let facts = data
            .into_iter()
            .next()
            .ok_or_else(|| format!("{}: the agent sent no facts", self.name))?;
        readable(&facts).map_err(|e| format!("{}: {e}", self.name))?;
        Ok(facts)
    }

    /// A fact the agent sent as text, when there is one.
    fn fact(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self.facts()?[key].as_str().map(str::to_owned))
    }

    /// This machine, said less about: see [`Remote::quiet`].
    pub fn quietly(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// What the machine's `status --json` prints. One whose configuration can't be read prints it
    /// and fails, which is as good.
    pub fn status(&self) -> Result<Value, String> {
        let mut printed = String::new();
        let ended = {
            let mut agent = self.agent()?;
            agent.client.most = MOST_OF_A_KIND;
            agent.client.call(&json!({ "verb": "status" }), |said| {
                if let Said::Out(line) = said {
                    printed += &line;
                    printed.push('\n');
                }
            })?
        };
        match serde_json::from_str(&printed) {
            Ok(status) => Ok(status),
            Err(e) => {
                self.ended("status", ended)?;
                Err(format!("{}: its status can't be read: {e}", self.name))
            }
        }
    }

    /// Everything the services of the machine's modules say of themselves that this caller may
    /// read, by kind: null when it may read none, or the machine's wrath knows none.
    pub fn kinds(&self) -> Result<Value, String> {
        let mut data = Value::Null;
        let mut agent = self.agent()?;
        agent.client.most = MOST_OF_A_KIND;
        agent.client.call(&json!({ "verb": "get" }), |said| {
            if let Said::Data(value) = said {
                data = value;
            }
        })?;
        Ok(data)
    }

    /// What the machine says of itself as `kind`, null when it says nothing. One that never stops
    /// talking is cut off.
    pub fn kind(&self, kind: &str) -> Result<Value, String> {
        self.agent()?.client.most = MOST_OF_A_KIND;
        let data = self.call(&json!({ "verb": "get", "kind": kind }))?;
        Ok(data.first().map_or(Value::Null, |said| said[kind].clone()))
    }

    /// What the machine recorded about itself when it was installed, such as its role.
    pub fn given(&self) -> Result<crate::machine::Given, String> {
        let file = crate::machine::MACHINE_FILE;
        let text = self.fact("machine")?.unwrap_or_default();
        crate::machine::Given::parse(&text, &format!("{}:{file}", self.name))
    }

    /// The machine's name as `ssh` is given it, without a user or port: `root@framework` is
    /// `framework`.
    pub fn host_name(&self) -> &str {
        let host = self.name.rsplit('@').next().unwrap_or(&self.name);
        host.split(':').next().unwrap_or(host)
    }

    /// The model the machine runs, or `None` when wrath didn't build what it runs.
    pub fn running_model(&self) -> Result<Option<Model>, String> {
        let text = self.fact("model")?.unwrap_or_default();
        if text.trim().is_empty() {
            return Ok(None);
        }
        Model::from_json(&text)
            .map(Some)
            .map_err(|e| format!("{}: {RUNNING_MODEL}: {e}", self.name))
    }

    /// The switch to what the machine runs that failed partway, with the model it started from,
    /// when there is one.
    fn unfinished(&self) -> Result<Option<(Unfinished, Option<Model>)>, String> {
        let facts = self.facts()?;
        let unfinished = &facts["unfinished"];
        let Some(error) = unfinished["error"].as_str() else {
            return Ok(None);
        };
        let from = unfinished["from_model"]
            .as_str()
            .and_then(|text| Model::from_json(text).ok());
        let unfinished = Unfinished {
            from: None,
            error: error.to_owned(),
        };
        Ok(Some((unfinished, from)))
    }

    /// What the system the machine runs says it was built from, when it says.
    pub fn running_built_from(&self) -> Result<Option<String>, String> {
        self.fact("built_from")
    }

    /// The machine's hardware inventory.
    pub fn hardware(&self) -> Result<Value, String> {
        Ok(self.facts()?["hardware"].take())
    }

    /// Sends what the machine lacks of `system`, built in `lab`, to its agent, which puts it in
    /// the store.
    fn send(&self, lab: &Lab, system: &StorePath) -> Result<(), String> {
        let closure = wrath_build::chain::runtime_closure(lab, system)?;
        let names: Vec<&str> = closure.iter().map(StorePath::hash).collect();
        let data = self.call(&json!({ "verb": "have", "paths": names }))?;
        let missing: Vec<String> = data
            .first()
            .and_then(|data| data["missing"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        if !self.quiet {
            eprintln!("copying {} store paths to {}", missing.len(), self.name);
        }
        let mut tar = pack(lab, system, &closure, &missing)?;
        let mut stream = tar.stdout.take().expect("piped");
        let sent = self.agent()?.client.send(&mut stream);
        let packed = tar.wait().map_err(|e| format!("tar: {e}"))?;
        let sent = sent?;
        if !packed.success() {
            return Err(format!("copying the system to {} failed", self.name));
        }
        self.ended("send", sent)
    }

    /// Copies `built`, a system built here, to the machine and switches it as `how` says, with
    /// the new system's own wrath.
    pub fn switch_built(&self, built: &Path, how: Switch) -> Result<(), String> {
        let name = built
            .file_name()
            .ok_or("a generation has a name")?
            .to_string_lossy()
            .into_owned();
        let system = StorePath::from_hash(&name);
        let lab = Lab::new(crate::places::work());
        self.send(&lab, &system)?;
        self.operate(apply_request(&system, how), &mut |line| self.say(line))
    }

    /// The files of the machine's keys it has sealed to its TPM, which base opens itself, so
    /// they needn't be decrypted here.
    fn sealed(&self) -> Result<Vec<&'static str>, String> {
        let facts = self.facts()?;
        let names = facts["sealed"].as_array().cloned().unwrap_or_default();
        Ok(crate::machine_keys::KEYS
            .iter()
            .filter(|(key, _)| names.iter().any(|name| name == key))
            .map(|(_, file)| *file)
            .collect())
    }

    /// What the machine's agent answers to `attest`: without `credential`, what it claims of its
    /// TPM; with one, the secret it opened.
    pub fn attest(&self, credential: Option<&[u8]>) -> Result<Value, String> {
        let mut request = json!({ "verb": "attest" });
        if let Some(credential) = credential {
            request["credential"] = json!(BASE64.encode(credential));
        }
        self.call(&request)?
            .into_iter()
            .next()
            .ok_or_else(|| format!("{}: the agent said nothing to `attest`", self.name))
    }

    /// What the machine says identifies it for a reset request: its name, its starmole node id
    /// and its firmware UUID, as far as it has them.
    pub fn identity(&self) -> Result<crate::reset::Identity, String> {
        let facts = self.facts()?;
        let text = |value: &Value| value.as_str().map(str::to_owned);
        Ok(crate::reset::Identity {
            name: text(&facts["name"]),
            node: text(&facts["node"]),
            uuid: crate::machines::uuid(&facts["hardware"]).map(str::to_owned),
            running: facts["running"]
                .as_str()
                .and_then(|path| Path::new(path).file_name()?.to_str().map(str::to_owned)),
        })
    }

    /// Asks the machine to take a signed reset request, `text` with `signature`, and the invite
    /// base joins starmole with. It reboots into base once it has, which may end the stream
    /// before the agent says it's done: once it said it took the request, that's taken.
    pub fn reset(&self, text: &str, signature: &str, invite: Option<&str>) -> Result<(), String> {
        let mut request = json!({ "verb": "reset", "request": text, "signature": signature });
        if let Some(invite) = invite {
            request["invite"] = json!(invite);
        }
        let taken = Cell::new(false);
        let ended = self.agent()?.client.call(&request, |said| match said {
            Said::Out(line) => {
                taken.set(taken.get() || line.starts_with(crate::agent::RESET_TAKEN));
                println!("{line}");
            }
            Said::Err(line) => eprintln!("{line}"),
            Said::Data(_) => {}
        });
        match ended {
            Ok(ended) => self.ended("reset", ended),
            Err(_) if taken.get() => Ok(()),
            Err(lost) => Err(format!("{}: {lost}", self.name)),
        }
    }

    /// Reboots the machine. It may go before its agent says how that went, which is as good once
    /// it was there to ask.
    fn reboot(&self) -> Result<(), String> {
        self.facts()?;
        let ended = self
            .agent()?
            .client
            .call(&json!({ "verb": "reboot" }), |_| {});
        match ended {
            Ok(ended) => self.ended("reboot", ended),
            Err(_) => Ok(()),
        }
    }

    /// `keep` or `rollback` on the machine, back to `generation` when one is given.
    pub fn roll_back_or_keep(&self, verb: &str, generation: Option<u32>) -> Result<(), String> {
        let mut request = json!({ "verb": verb });
        if let Some(generation) = generation {
            request["generation"] = json!(generation);
        }
        self.operate(request, &mut |line| self.say(line))
    }

    /// Runs a command a module adds on the machine: `words` are its name and then its arguments,
    /// which the machine, who knows its commands, tells apart.
    pub fn command(&self, words: &[String]) -> Result<(), String> {
        let request = json!({ "verb": "command", "words": words });
        self.operate(request, &mut |line| self.say(line))
    }

    /// `wrath --host NAME agent`: passes `requests` on to the machine's agent, and what it says
    /// back on to `replies`, for another program that reaches machines as wrath does. The machine
    /// is reached once, before the first request. A command that loses the agent while it runs
    /// is followed again, as here; its errors go to the terminal.
    pub fn relay(&self, requests: impl BufRead, mut replies: impl Write) -> Result<(), String> {
        self.reach()?;
        // Writing fails only when the caller has gone, which ends the requests too.
        let mut emit = |reply: Value| {
            let _ = writeln!(replies, "{reply}").and_then(|()| replies.flush());
        };
        for line in requests.lines() {
            let line = line.map_err(|e| format!("the requests: {e}"))?;
            let request: Value = serde_json::from_str(&line)
                .map_err(|e| format!("a request that isn't JSON: {e}"))?;
            let verb = request["verb"].as_str().unwrap_or_default().to_owned();
            let ended = match verb.as_str() {
                // Its archive follows in pieces that aren't lines.
                "send" => Err("`send` isn't passed on; `apply --host` sends".to_owned()),
                "command" => self.operate(request, &mut |line| emit(json!({ "out": line }))),
                _ => self
                    .agent()?
                    .client
                    .call(&request, |said| {
                        emit(match said {
                            Said::Out(line) => json!({ "out": line }),
                            Said::Err(line) => json!({ "err": line }),
                            Said::Data(data) => json!({ "data": data }),
                        });
                    })
                    .and_then(|ended| self.ended(&verb, ended)),
            };
            emit(match ended {
                Ok(()) => json!({ "exit": 0 }),
                Err(error) => json!({ "exit": 1, "error": error }),
            });
        }
        Ok(())
    }

    /// Prints a line the machine said, unless quiet.
    fn say(&self, line: &str) {
        if !self.quiet {
            println!("{line}");
        }
    }
}

impl Ssh {
    /// `ssh` to `name`, over the shared connection and saying only errors of its own.
    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(&self.command[0]);
        command
            .args(&self.command[1..])
            .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60", "-o"])
            .arg(format!("ControlPath={}/%C", self.shared.path().display()))
            .args(["-o", "LogLevel=ERROR"])
            .arg("--")
            .arg(name);
        command
    }

    /// How root's agent starts on `name`, found out the first time: as the login when it's
    /// root's, else through sudo, asking for its password when sudo wants one, unless it's
    /// `unattended`.
    fn sudo(&self, name: &str, unattended: bool) -> Result<Sudo, String> {
        if let Some(sudo) = self.sudo.borrow().clone() {
            return Ok(sudo);
        }
        let quietly = |script: &str| {
            let mut command = self.command(name);
            command.arg(script).stdin(Stdio::null());
            command
        };
        let id = process::output(&mut quietly("id -u"), &format!("{name}: `id -u` failed"))?;
        let sudo = if String::from_utf8_lossy(&id).trim() == "0" {
            Sudo::Root
        } else if quietly("sudo -n true")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            Sudo::NoPassword
        } else if unattended {
            return Err(format!("sudo on {name} asks for a password"));
        } else {
            let host = name.rsplit('@').next().unwrap_or(name);
            let password = read_password(&format!("sudo password on {host}: "))?;
            // Checked first: a wrong password given to the agent's sudo would have it read the
            // requests that follow as more tries.
            if !self.sudo_accepts(name, &password)? {
                return Err(format!("sudo on {name} didn't take the password"));
            }
            Sudo::Password(password)
        };
        *self.sudo.borrow_mut() = Some(sudo.clone());
        Ok(sudo)
    }

    /// Whether sudo on `name` takes `password`.
    fn sudo_accepts(&self, name: &str, password: &str) -> Result<bool, String> {
        let mut child = self
            .command(name)
            .arg("sudo -S -p '' -k true")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run ssh: {e}"))?;
        let mut stdin = child.stdin.take().expect("piped");
        let _ = writeln!(stdin, "{password}");
        drop(stdin);
        let status = child.wait().map_err(|e| format!("ssh: {e}"))?;
        Ok(status.success())
    }
}

/// Reads a password from the terminal without showing it. Keys pressed before the prompt was
/// shown, such as an enter after a one-key answer, are dropped so they can't answer it.
pub(crate) fn read_password(prompt: &str) -> Result<String, String> {
    use rustix::termios::{
        LocalModes, OptionalActions, QueueSelector, tcflush, tcgetattr, tcsetattr,
    };
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|e| format!("a password needs a terminal: {e}"))?;
    let shown = tcgetattr(&tty).map_err(|e| format!("terminal: {e}"))?;
    let mut hidden = shown.clone();
    hidden.local_modes.remove(LocalModes::ECHO);
    let mut out = &tty;
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
    let _ = tcflush(&tty, QueueSelector::IFlush);
    tcsetattr(&tty, OptionalActions::Now, &hidden).map_err(|e| format!("terminal: {e}"))?;
    let mut password = String::new();
    let read = BufReader::new(&tty).read_line(&mut password);
    let _ = tcsetattr(&tty, OptionalActions::Now, &shown);
    let _ = writeln!(out);
    read.map_err(|e| format!("terminal: {e}"))?;
    Ok(password.trim_end_matches(['\n', '\r']).to_owned())
}

/// Whether [`say_nothing_of_how`] was called.
static SILENT: AtomicBool = AtomicBool::new(false);

/// From now on, leaves out how each machine is reached, for a command another program runs.
pub fn say_nothing_of_how() {
    SILENT.store(true, Ordering::Relaxed);
}

/// Says how a machine is reached, once per command however often it's reached.
fn say_how(how: &str) {
    static SAID: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    let first = SAID
        .lock()
        .map_or(true, |mut said| said.insert(how.to_owned()));
    if first && !SILENT.load(Ordering::Relaxed) {
        eprintln!("{how}");
    }
}

/// How many machines are asked at once. Each can take two connections to starmole for a moment, and
/// its daemon lets a user other than root have 32.
const AT_ONCE: usize = 16;

/// What `ask` says of each of `names`, in their order: many at once, each with `patience` to
/// answer. One that's stuck is left behind, and ends with this command.
pub fn ask_each<T: Send + 'static>(
    names: &[String],
    patience: Duration,
    ask: fn(&str) -> Result<T, String>,
) -> Vec<Result<T, String>> {
    let next = AtomicUsize::new(0);
    let asker = || {
        let mut said = Vec::new();
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            let Some(name) = names.get(at).cloned() else {
                return said;
            };
            let (send, answer) = mpsc::channel();
            std::thread::spawn(move || send.send(ask(&name)));
            let late = |_| Err("it took too long".to_owned());
            said.push((at, answer.recv_timeout(patience).unwrap_or_else(late)));
        }
    };
    let mut said: Vec<_> = std::thread::scope(|scope| {
        let askers: Vec<_> = (0..names.len().min(AT_ONCE))
            .map(|_| scope.spawn(asker))
            .collect();
        askers
            .into_iter()
            .flat_map(|asker| asker.join().expect("asking doesn't panic"))
            .collect()
    });
    said.sort_by_key(|(at, _)| *at);
    said.into_iter().map(|(_, answer)| answer).collect()
}

/// The local starmole, as `WRATH_STARMOLE` says, or else `starmole`.
pub fn starmole() -> Vec<String> {
    command_from("WRATH_STARMOLE", "starmole")
}

/// The command in the environment variable `variable`, with its options, or else `default`.
fn command_from(variable: &str, default: &str) -> Vec<String> {
    let command = std::env::var(variable)
        .ok()
        .filter(|command| !command.trim().is_empty())
        .unwrap_or_else(|| default.to_owned());
    command.split_whitespace().map(str::to_owned).collect()
}

/// Whether the local starmole reaches `name` and it offers this machine the wrath agent, or why
/// not. A name with a user or a port is one for SSH, which needs no reason.
fn offers_agent(starmole: &[String], name: &str) -> Result<(), Option<String>> {
    if name.contains(['@', ':']) {
        return Err(None);
    }
    let listed = Command::new(&starmole[0])
        .args(&starmole[1..])
        .args(["services", name, "--json"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            Some(match e.kind() {
                std::io::ErrorKind::NotFound => "starmole isn't installed here".to_owned(),
                _ => format!("starmole didn't run: {e}"),
            })
        })?;
    if !listed.status.success() {
        let said = String::from_utf8_lossy(&listed.stderr);
        let said = said
            .lines()
            .rfind(|line| !line.trim().is_empty())
            .unwrap_or("nothing");
        return Err(Some(format!("starmole says: {}", said.trim())));
    }
    offers_wrath(&String::from_utf8_lossy(&listed.stdout)).map_err(Some)
}

/// Whether `starmole services NAME --json` printed a list with the wrath agent in it.
fn offers_wrath(printed: &str) -> Result<(), String> {
    let listed: Value = serde_json::from_str(printed)
        .map_err(|e| format!("starmole's answer isn't the list wrath reads: {e}"))?;
    let mut services = listed["services"].as_array().into_iter().flatten();
    if services.any(|service| service == "wrath") {
        Ok(())
    } else {
        Err("it doesn't offer you the wrath agent".into())
    }
}

/// Opens a stream to the wrath agent on `name` with `command`, giving it `password` first when
/// sudo on the way wants one, and checks the agent speaks the protocol this wrath does.
fn open_agent(mut command: Command, name: &str, password: Option<&str>) -> Result<Reached, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut opened = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let input = BufReader::new(opened.stdout.take().expect("piped"));
    let mut output = opened.stdin.take().expect("piped");
    if let Some(password) = password {
        writeln!(output, "{password}").map_err(|e| format!("{program}: {e}"))?;
    }
    let mut reached = Reached {
        client: Client::new(Box::new(input), Box::new(output)),
        opened: Some(opened),
        operations: false,
    };
    // Nothing is known yet of who answers.
    reached.client.most = MOST_OF_A_KIND;
    let mut protocol = None;
    let mut operations = false;
    let ended = reached.client.call(&json!({ "verb": "hello" }), |said| {
        if let Said::Data(data) = said {
            protocol = data["protocol"].as_str().map(str::to_owned);
            operations = data["verbs"]
                .as_array()
                .is_some_and(|verbs| verbs.iter().any(|verb| verb == "operation"));
        }
    });
    reached.client.most = u64::MAX;
    reached.operations = operations;
    match (ended, protocol) {
        (Ok(ended), Some(protocol)) if ended.exit == 0 && protocol == crate::agent::PROTOCOL => {
            Ok(reached)
        }
        (Ok(_), Some(protocol)) => Err(format!(
            "{name}'s wrath agent speaks {protocol}, and this wrath {}",
            crate::agent::PROTOCOL
        )),
        (Ok(ended), None) => Err(format!(
            "{name}'s wrath agent didn't say hello: {}",
            ended.error.unwrap_or_default()
        )),
        (Err(e), _) => Err(format!("reaching {name}'s wrath agent: {e}")),
    }
}

/// `tar` writing an archive of the store paths of `closure` that are `missing`, laid out as the
/// work directory is: the paths in `store`, and beside it the records of the builds that made the
/// system, so the machine knows it has them.
fn pack(
    lab: &Lab,
    system: &StorePath,
    closure: &BTreeSet<StorePath>,
    missing: &[String],
) -> Result<Child, String> {
    let records = wrath_build::records::of(lab, system, closure)?;
    Command::new("tar")
        .args(["--owner=0", "--group=0", "--numeric-owner", "-C"])
        .arg(&lab.work)
        .arg("-cf")
        .arg("-")
        .args(missing.iter().map(|hash| format!("store/{hash}")))
        .args(&records)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run tar: {e}"))
}

/// Whether this wrath reads `value`, which says its `format`: this wrath's, or the one before.
/// An agent from before formats sends none, which reads as the first.
fn readable(value: &Value) -> Result<(), String> {
    let ours = u64::from(generations::JSON_FORMAT);
    let theirs = value["format"].as_u64().unwrap_or(1);
    if theirs > ours {
        Err(format!(
            "its wrath speaks format {theirs}, newer than this one's {ours}; update wrath here"
        ))
    } else if theirs + 1 < ours {
        Err(format!(
            "its wrath speaks format {theirs}, older than this one reads; update wrath there"
        ))
    } else {
        Ok(())
    }
}

/// The agent's request to switch to `system`, already in its store, as `how` says.
fn apply_request(system: &StorePath, how: Switch) -> Value {
    let mut request = match how {
        // `--automatic` runs on the machine itself, never through `--host`.
        Switch::Apply | Switch::Automatic => json!({ "how": "now" }),
        Switch::Boot => json!({ "how": "boot" }),
        Switch::Try(seconds) => json!({ "how": "try", "seconds": seconds }),
        Switch::TryBoot => json!({ "how": "try-boot" }),
    };
    request["verb"] = json!("apply");
    request["system"] = json!(system.hash());
    if crate::guard::skipped() {
        request["no_guards"] = json!(true);
    }
    if let Some(from) = crate::config_from::get() {
        request["config_from"] = json!(from.to_arg());
    }
    request
}

/// Builds `model` here and switches the machine to it, showing the plan against what the
/// machine runs and asking first. The machine's requirements and its own values are checked
/// and filled in on it, by the system's own wrath.
pub fn apply(
    config: &Path,
    model: Model,
    remote: &Remote,
    how: Switch,
    yes: bool,
) -> Result<ExitCode, String> {
    let model = generations::locked(config, model)?;
    // After a switch that failed partway, the plan is from where it started, so switching again
    // does all it didn't.
    let (running, unfinished) = match remote.unfinished()? {
        Some((unfinished, from)) => {
            println!("{}", generations::unfinished_note(&unfinished.error));
            (from, true)
        }
        None => (remote.running_model()?, false),
    };
    let rebuilt = generations::rebuilt(&model, remote.running_built_from()?.as_deref());
    let same = running.as_ref().is_some_and(|r| r.hash() == model.hash());
    if same && !unfinished && rebuilt.as_ref().is_some_and(Vec::is_empty) {
        println!("{} runs model {} already", remote.name, &model.hash()[..16]);
        return Ok(ExitCode::SUCCESS);
    }
    let plan = wrath_model::plan(running.as_ref().unwrap_or(&Model::default()), &model);
    let plan = generations::with_rebuilt(plan, rebuilt);
    if running.is_some() {
        crate::print_plan(&plan);
    } else {
        println!(
            "wrath didn't build what {} runs, so all of it is new: {}",
            remote.name,
            plan.summary(5)
        );
    }
    if !generations::confirmed(yes, &format!("switch {} to it?", remote.name))? {
        println!("nothing changed");
        return Ok(ExitCode::SUCCESS);
    }
    let built = generations::build_generation(&model, false)?;
    remote.switch_built(&built, how)?;
    if let Some(note) = running.and(plan.tier()).and_then(generations::full_effect) {
        println!("{note}");
    }
    Ok(ExitCode::SUCCESS)
}

/// How `install --host` installs another machine.
pub struct Installing<'a> {
    pub name: Option<&'a str>,
    pub role: Option<&'a str>,
    pub hardware: Option<&'a str>,
    /// The disks given with `--disk`; without any, the machine matches its own.
    pub disks: &'a [String],
    pub wipe: bool,
    /// Where the disks' passphrase is, instead of asking for it.
    pub passphrase: Option<&'a Path>,
    /// An age identity that decrypts the machine's keys here.
    pub identity: Option<&'a Path>,
    /// Where the passphrase the machine's keys are encrypted to is, instead of asking for it.
    pub key_passphrase: Option<&'a Path>,
    /// A starmole invite the new system joins its network with.
    pub join: Option<&'a Path>,
    pub yes: bool,
    pub test: bool,
    /// Reboot the machine into what was installed.
    pub reboot: bool,
}

/// Builds `model` here and installs it on `remote`, a machine booted from a live system: what it
/// lacks of the system, the configuration, the machine's keys decrypted here, the disks'
/// passphrase and the invite go to its agent, whose own install lays out its disks. Everything is
/// read and decrypted before the machine is asked to change anything.
pub fn install(
    config: &Path,
    model: Model,
    remote: &Remote,
    how: &Installing,
) -> Result<ExitCode, String> {
    let storage = model
        .base
        .get("storage")
        .ok_or("the configuration describes no disks to install on; add them under `[disks]`")?;
    let invite = how
        .join
        .map(|file| crate::install::invite(file, &model))
        .transpose()?;
    let hostname = match model.options.get("system.hostname") {
        Some(wrath_eval::Value::Str(hostname)) => Some(hostname.as_str()),
        _ => None,
    };
    let name = how.name.or(hostname);
    // Base opens the keys sealed to the machine's TPM itself.
    let sealed = remote.sealed()?;
    let keys =
        crate::install::decrypt_keys(config, name, how.identity, how.key_passphrase, &sealed)?;
    let encrypted = crate::install::partitions(storage)
        .iter()
        .any(|partition| partition.encrypt);
    let passphrase = match how.passphrase {
        _ if !encrypted => None,
        Some(file) => Some(crate::machine_keys::read_passphrase(file)?),
        None => Some(crate::machine_keys::new_passphrase("the disks")?),
    };
    let question = format!(
        "install {} on {}{}?",
        name.unwrap_or("the configuration"),
        remote.name,
        if how.wipe { ", erasing its disks" } else { "" }
    );
    if !generations::confirmed(how.yes, &question)? {
        println!("nothing changed");
        return Ok(ExitCode::SUCCESS);
    }
    let built = generations::build_generation(&model, how.test)?;
    let name_in_store = built
        .file_name()
        .ok_or("a generation has a name")?
        .to_string_lossy()
        .into_owned();
    let system = StorePath::from_hash(&name_in_store);
    remote.send(&Lab::new(crate::places::work()), &system)?;
    let mut request = json!({
        "verb": "install",
        "system": system.hash(),
        "config": BASE64.encode(pack_config(config)?),
        "disks": how.disks,
        "wipe": how.wipe,
        "test": how.test,
        "keys": keys
            .iter()
            .filter_map(|(file, secret)| {
                let (key, _) = crate::machine_keys::KEYS.iter().find(|(_, f)| f == file)?;
                Some((key.to_string(), json!(BASE64.encode(secret))))
            })
            .collect::<serde_json::Map<_, _>>(),
    });
    let given = [
        ("name", how.name),
        ("role", how.role),
        ("hardware", how.hardware),
        ("passphrase", passphrase.as_deref()),
        ("join", invite.as_deref()),
    ];
    for (field, value) in given {
        if let Some(value) = value {
            request[field] = json!(value);
        }
    }
    remote.operate(request, &mut |line| remote.say(line))?;
    if !how.reboot {
        println!(
            "installed on {}; it starts from its disks at the next boot",
            remote.name
        );
        return Ok(ExitCode::SUCCESS);
    }
    remote
        .reboot()
        .map_err(|e| format!("installed, but it couldn't be rebooted: {e}"))?;
    println!("installed on {}, which reboots into it", remote.name);
    Ok(ExitCode::SUCCESS)
}

/// The configuration at `config` as a compressed archive, without what version control keeps or
/// this command's own store, which is beside it when wrath runs there.
fn pack_config(config: &Path) -> Result<Vec<u8>, String> {
    process::output(
        Command::new("tar")
            .args(["--exclude=./.jj", "--exclude=./.git"])
            .args(crate::places::without_work(config))
            .args(["-czf", "-", "-C"])
            .arg(config)
            .arg("."),
        &format!("cannot pack {}", config.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixStream;

    /// A machine at a temporary root, running a system whose wrath says its arguments and exits
    /// with `exit`, and `remote` reaching its agent.
    fn reached(exit: i32) -> (tempfile::TempDir, Remote) {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("wrath/store").join("1".repeat(40));
        fs::create_dir_all(system.join("bin")).unwrap();
        fs::create_dir_all(system.join("etc/wrath")).unwrap();
        fs::write(
            system.join("etc/wrath/model.json"),
            Model::default().canonical(),
        )
        .unwrap();
        let wrath = system.join("bin/wrath");
        crate::fake_program(
            &wrath,
            &format!("#!/bin/sh\necho \"did $1\"\nexit {exit}\n"),
        );
        fs::create_dir_all(root.path().join("run")).unwrap();
        crate::agent::tests::fake_systemd(root.path(), &system);
        std::os::unix::fs::symlink(&system, root.path().join("run/system")).unwrap();
        let machine_file = root.path().join(&crate::machine::MACHINE_FILE[1..]);
        fs::create_dir_all(machine_file.parent().unwrap()).unwrap();
        fs::write(machine_file, "role = \"server\"\n").unwrap();

        let (ours, theirs) = UnixStream::pair().unwrap();
        let served = root.path().to_owned();
        let output = theirs.try_clone().unwrap();
        std::thread::spawn(move || {
            crate::agent::serve(
                &served,
                crate::agent::Opened::Root,
                BufReader::new(theirs),
                output,
            )
        });
        let remote = Remote::new("w-01@here").unwrap().quietly();
        let client = Client::new(
            Box::new(BufReader::new(ours.try_clone().unwrap())) as Box<dyn BufRead>,
            Box::new(ours) as Box<dyn Write>,
        );
        *remote.agent.borrow_mut() = Some(Reached {
            client,
            opened: None,
            operations: true,
        });
        (root, remote)
    }

    #[test]
    fn through_the_agent_the_machine_says_what_it_runs_and_its_role_without_ssh() {
        let (_root, remote) = reached(0);
        assert_eq!(remote.running_model().unwrap(), Some(Model::default()));
        assert_eq!(remote.given().unwrap().role.as_deref(), Some("server"));
        assert_eq!(remote.running_built_from().unwrap(), None);
        assert!(remote.unfinished().unwrap().is_none());
        remote.reach().unwrap();
        assert_eq!(remote.roll_back_or_keep("keep", None), Ok(()));
    }

    /// A machine waits for its turn with its stream open, as when a cluster's nodes join one at
    /// a time, and the quiet before its own call isn't the agent's.
    #[test]
    fn a_stream_that_waited_its_turn_isnt_taken_for_a_lost_one() {
        let (_root, remote) = reached(0);
        let mut reached = remote.agent.take().unwrap();
        let waited = Instant::now().checked_sub(SILENCE * 3).unwrap();
        *reached.client.heard().lock().unwrap() = waited;
        reached.opened = Some(Command::new("sleep").arg("60").spawn().unwrap());
        let _watch = reached.watch();
        std::thread::sleep(Duration::from_millis(1500));
        let ended = reached.opened.as_mut().unwrap().try_wait().unwrap();
        assert!(ended.is_none(), "{ended:?}");
    }

    #[test]
    fn another_machine_goes_back_to_the_generation_asked_for() {
        let (root, remote) = reached(0);
        assert_eq!(remote.roll_back_or_keep("rollback", Some(3)), Ok(()));
        let ran = std::fs::read_to_string(root.path().join("systemd-run.log")).unwrap();
        assert!(ran.contains("rollback 3"), "{ran}");
    }

    #[test]
    fn what_fails_through_the_agent_says_which_machine_it_failed_on() {
        let (_root, remote) = reached(1);
        assert_eq!(
            remote.roll_back_or_keep("rollback", None),
            Err("`rollback` on w-01@here failed".into())
        );
        assert_eq!(
            remote.call(&json!({ "verb": "shell" })).map(drop),
            Err("w-01@here: there's no verb `shell`".into())
        );
    }

    #[test]
    fn the_relay_passes_requests_on_and_says_how_each_ended() {
        let (_root, remote) = reached(0);
        let requests = [
            json!({ "verb": "facts" }),
            json!({ "verb": "shell" }),
            json!({ "verb": "send" }),
        ];
        let requests: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let mut replies = Vec::new();
        remote.relay(requests.as_bytes(), &mut replies).unwrap();
        let replies: Vec<Value> = String::from_utf8(replies)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let [facts, ended, shell, send] = &replies[..] else {
            panic!("{replies:?}");
        };
        assert!(facts["data"]["machine"].is_string(), "{facts}");
        assert_eq!(*ended, json!({ "exit": 0 }));
        assert_eq!(shell["error"], "w-01@here: there's no verb `shell`");
        assert_eq!(send["exit"], 1);
    }

    #[test]
    fn facts_are_read_in_this_wraths_format_or_the_one_before() {
        let ours = u64::from(generations::JSON_FORMAT);
        assert!(readable(&json!({ "format": ours })).is_ok());
        assert!(readable(&json!({})).is_ok());
        let newer = readable(&json!({ "format": ours + 1 })).unwrap_err();
        assert!(newer.contains("update wrath here"), "{newer}");
    }

    #[test]
    fn the_agent_is_used_when_starmole_lists_it_for_a_plain_name() {
        assert_eq!(
            offers_wrath(r#"{"peer":"w-01","services":["ssh","wrath"]}"#),
            Ok(())
        );
        assert_eq!(
            offers_wrath(r#"{"peer":"w-01","services":["ssh"]}"#),
            Err("it doesn't offer you the wrath agent".into())
        );
        assert!(
            offers_wrath("not json")
                .unwrap_err()
                .starts_with("starmole's answer")
        );
        // Never asked: a user or a port means SSH, and that needs no reason.
        let missing = ["/nonexistent/starmole".to_owned()];
        assert_eq!(offers_agent(&missing, "root@w-01"), Err(None));
        assert_eq!(
            offers_agent(&missing, "w-01"),
            Err(Some("starmole isn't installed here".into()))
        );
    }

    #[test]
    fn starmoles_reason_for_not_reaching_a_machine_is_passed_on() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("starmole");
        fs::write(&fake, "echo 'unknown peer \"w-09\"' >&2\nexit 1\n").unwrap();
        // Run by sh: a file just written can't be executed while another test is forking.
        let starmole = ["/bin/sh".to_owned(), fake.to_string_lossy().into_owned()];
        assert_eq!(
            offers_agent(&starmole, "w-09"),
            Err(Some("starmole says: unknown peer \"w-09\"".into()))
        );
    }

    #[test]
    fn the_agent_is_asked_to_switch_as_the_command_says() {
        let system = StorePath::from_hash(&"a".repeat(40));
        assert_eq!(
            apply_request(&system, Switch::Try(60)),
            json!({ "verb": "apply", "system": "a".repeat(40), "how": "try", "seconds": 60 })
        );
        assert_eq!(apply_request(&system, Switch::TryBoot)["how"], "try-boot");
        assert_eq!(apply_request(&system, Switch::Boot)["how"], "boot");
        assert_eq!(apply_request(&system, Switch::Apply)["how"], "now");
    }

    #[test]
    fn a_machine_is_named_without_its_user_or_port() {
        for (given, name) in [
            ("root@framework", "framework"),
            ("framework", "framework"),
            ("me@w-01:2222", "w-01"),
        ] {
            assert_eq!(Remote::new(given).unwrap().host_name(), name);
        }
    }

    #[test]
    fn a_modules_command_reaches_the_machine_word_for_word() {
        let (_root, remote) = reached(0);
        let refused = remote.command(&["kube".into(), "status".into()]);
        assert_eq!(
            refused,
            Err("w-01@here: there's no command `kube status` here".into())
        );
    }

    #[test]
    fn over_ssh_the_running_systems_agent_starts_as_root() {
        let dir = tempfile::tempdir().unwrap();
        let said = dir.path().join("said");
        // An ssh that logs in as root, whose agent keeps what it was started as and first read.
        let fake = dir.path().join("ssh");
        crate::fake_program(
            &fake,
            &format!(
                "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in\n\
                 'id -u') echo 0 ;;\n\
                 *) echo \"$last\" > {said}; read -r line; echo \"$line\" >> {said}\n\
                 echo '{{\"data\":{{\"protocol\":\"{protocol}\",\"verbs\":[]}}}}'\n\
                 echo '{{\"exit\":0}}' ;;\nesac\n",
                said = said.display(),
                protocol = crate::agent::PROTOCOL,
            ),
        );
        let remote = Remote {
            name: "root@w-01".into(),
            way: Way::Ssh(Ssh {
                command: vec![fake.to_string_lossy().into_owned()],
                shared: tempfile::tempdir().unwrap(),
                sudo: RefCell::new(None),
            }),
            quiet: true,
            unattended: false,
            agent: RefCell::new(None),
        };
        remote.reach().unwrap();
        let said = fs::read_to_string(&said).unwrap();
        let mut lines = said.lines();
        assert_eq!(
            lines.next(),
            Some("/run/system/bin/wrath agent --front root")
        );
        assert!(lines.next().unwrap().contains("\"hello\""), "{said}");
    }
}
