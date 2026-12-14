//! `--host NAME`: building a configuration here and switching another machine to it. When the
//! local starmole reaches `NAME` and it offers the wrath agent, that's the way; otherwise it's
//! SSH, which needs root through `sudo` when the login isn't root's. Either way the machine
//! needs nothing to build with: what it lacks of the system is copied into its store first.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wrath_build::store::{Lab, STORE_DIR, StorePath, is_entry};
use wrath_model::Model;

use crate::activate::{UNFINISHED, Unfinished};
use crate::agent::{Client, Ended, Said};
use crate::generations::{self, Switch};

/// How long an agent following an operation may say nothing before its stream counts as lost.
const SILENCE: Duration = Duration::from_secs(20);

/// How long a switch's caller tries to reach the agent again after losing it.
const REACHED_AGAIN: Duration = Duration::from_secs(120);

/// Where a system keeps its model, on the machine it runs on.
const RUNNING_MODEL: &str = "/run/system/etc/wrath/model.json";

/// A machine reached with `ssh NAME`, so `~/.ssh/config` and the agent apply. `WRATH_SSH`
/// replaces `ssh`, with options, such as `ssh -p 2222`. The connections share one, so a password
/// or a new host key is asked for once.
pub struct Remote {
    name: String,
    ssh: Vec<String>,
    shared: tempfile::TempDir,
    /// Leaves out what copying and switching say as they go, as watching does, which says one
    /// line of its own.
    quiet: bool,
    /// A root shell on the machine that root commands go through, once [`Remote::hold_root`]
    /// opened it.
    held: RefCell<Option<RootShell>>,
    /// The machine's wrath agent, when starmole reaches it; then SSH isn't used at all.
    agent: Option<RefCell<Reached>>,
    /// The starmole command that reached the agent, to reach it again after a switch restarted
    /// it.
    starmole: Option<Vec<String>>,
}

/// A stream to the machine's wrath agent.
struct Reached {
    client: Client<Box<dyn BufRead>, Box<dyn Write>>,
    /// What opened the stream, `starmole open --stdio`, which ends when the stream does.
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

/// A watch on a stream, which ends when dropped.
struct Watch(Arc<AtomicBool>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Remote {
    pub fn new(name: &str) -> Result<Self, String> {
        let ssh = command_from("WRATH_SSH", "ssh");
        let mut remote = Self {
            name: name.to_owned(),
            ssh,
            shared: tempfile::tempdir().map_err(|e| format!("cannot make a directory: {e}"))?,
            quiet: false,
            held: RefCell::new(None),
            agent: None,
            starmole: None,
        };
        let starmole = command_from("WRATH_STARMOLE", "starmole");
        match offers_agent(&starmole, name) {
            Ok(()) => {
                say_how(&format!("reaching {name} through starmole"));
                remote.agent = Some(RefCell::new(open_agent(&starmole, name)?));
                remote.starmole = Some(starmole);
            }
            Err(Some(why)) => say_how(&format!("reaching {name} over SSH: {why}")),
            Err(None) => {}
        }
        Ok(remote)
    }

    /// Whether starmole reaches the agent on `name`, for asking machines nobody named.
    pub fn offers_agent(name: &str) -> bool {
        offers_agent(&command_from("WRATH_STARMOLE", "starmole"), name).is_ok()
    }

    /// Sends `request` to the machine's agent, printing what it says unless quiet, and returns
    /// the data it sent back.
    fn call(&self, agent: &RefCell<Reached>, request: &Value) -> Result<Vec<Value>, String> {
        let mut data = Vec::new();
        let ended = agent.borrow_mut().client.call(request, |said| match said {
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
    fn operate(
        &self,
        agent: &RefCell<Reached>,
        mut request: Value,
        out: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        let verb = request["verb"].as_str().unwrap_or_default().to_owned();
        let id = crate::agent::operation::new_id();
        request["id"] = json!(id);
        let seen = std::cell::Cell::new(0);
        let mut print = |said: Said| match said {
            Said::Out(line) => {
                seen.set(seen.get() + 1);
                out(&line);
            }
            Said::Err(line) if !self.quiet => eprintln!("{line}"),
            Said::Err(_) | Said::Data(_) => {}
        };
        let mut call = |request: &Value| {
            let _watch = agent.borrow().watch();
            agent.borrow_mut().client.call(request, &mut print)
        };
        let mut lost = match call(&request) {
            Ok(ended) => return self.ended(&verb, ended),
            Err(lost) => lost,
        };
        let Some(starmole) = &self.starmole else {
            return Err(lost);
        };
        let doing = if verb == "command" { "ran" } else { "switched" };
        eprintln!(
            "lost {}'s agent while it {doing}; following it once it's back",
            self.name
        );
        let deadline = Instant::now() + REACHED_AGAIN;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(2));
            let Ok(reached) = open_agent(starmole, &self.name) else {
                continue;
            };
            *agent.borrow_mut() = reached;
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
    fn facts(&self, agent: &RefCell<Reached>) -> Result<Value, String> {
        let data = self.call(agent, &json!({ "verb": "facts" }))?;
        let facts = data
            .into_iter()
            .next()
            .ok_or_else(|| format!("{}: the agent sent no facts", self.name))?;
        readable(&facts).map_err(|e| format!("{}: {e}", self.name))?;
        Ok(facts)
    }

    /// A fact the agent sent as text, when there is one.
    fn fact(&self, agent: &RefCell<Reached>, key: &str) -> Result<Option<String>, String> {
        Ok(self.facts(agent)?[key].as_str().map(str::to_owned))
    }

    /// This machine, said less about: see [`Remote::quiet`].
    pub fn quietly(mut self) -> Self {
        self.quiet = true;
        self
    }

    fn ssh(&self) -> Command {
        self.ssh_with(&[])
    }

    /// `ssh` with `options` before the machine's name.
    fn ssh_with(&self, options: &[&str]) -> Command {
        let mut command = Command::new(&self.ssh[0]);
        command
            .args(&self.ssh[1..])
            .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60", "-o"])
            .arg(format!("ControlPath={}/%C", self.shared.path().display()))
            .args(options)
            .arg("--")
            .arg(&self.name);
        command
    }

    /// What `script` prints on the machine, run by its login shell.
    fn output(&self, script: &str) -> Result<String, String> {
        let output = self
            .ssh()
            .arg(script)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run ssh: {e}"))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(format!(
            "{}: `{script}` failed: {}",
            self.name,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }

    /// What the machine recorded about itself when it was installed, such as its role.
    pub fn given(&self) -> Result<crate::machine::Given, String> {
        let file = crate::machine::MACHINE_FILE;
        let text = match &self.agent {
            Some(agent) => self.fact(agent, "machine")?.unwrap_or_default(),
            None => self.output(&format!("cat {file} 2>/dev/null || true"))?,
        };
        crate::machine::Given::parse(&text, &format!("{}:{file}", self.name))
    }

    /// The machine as it was named, for a command that names it again.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The machine's name as `ssh` is given it, without a user or port: `root@framework` is
    /// `framework`.
    pub fn host_name(&self) -> &str {
        let host = self.name.rsplit('@').next().unwrap_or(&self.name);
        host.split(':').next().unwrap_or(host)
    }

    /// The model the machine runs, or `None` when wrath didn't build what it runs.
    pub fn running_model(&self) -> Result<Option<Model>, String> {
        let text = match &self.agent {
            Some(agent) => self.fact(agent, "model")?.unwrap_or_default(),
            None => self.output(&format!("cat {RUNNING_MODEL} 2>/dev/null || true"))?,
        };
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
        if let Some(agent) = &self.agent {
            let facts = self.facts(agent)?;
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
            return Ok(Some((unfinished, from)));
        }
        let text = self.output(&format!("cat /{UNFINISHED} 2>/dev/null || true"))?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        let running = self.output("readlink -f /run/system")?;
        let Some(unfinished) = Unfinished::parse(&text, Path::new(running.trim())) else {
            return Ok(None);
        };
        // Only a store path goes into the command.
        let entry = unfinished
            .from
            .as_deref()
            .and_then(|from| from.strip_prefix(STORE_DIR).ok());
        let from = match entry.and_then(Path::to_str).filter(|name| is_entry(name)) {
            Some(from) => {
                let path = format!("{STORE_DIR}/{from}/etc/wrath/model.json");
                let text = self.output(&format!("cat {path} 2>/dev/null || true"))?;
                Model::from_json(&text).ok()
            }
            None => None,
        };
        Ok(Some((unfinished, from)))
    }

    /// What the system the machine runs says it was built from, when it says.
    pub fn running_built_from(&self) -> Result<Option<String>, String> {
        if let Some(agent) = &self.agent {
            return self.fact(agent, "built_from");
        }
        let keys = wrath_build::graph::PACKAGE_KEYS;
        let text = self.output(&format!("cat /run/system/{keys} 2>/dev/null || true"))?;
        Ok((!text.trim().is_empty()).then_some(text))
    }

    /// Copies what the machine lacks of `system`, built in `lab`, into a new directory on it,
    /// and returns that directory, or `None` when it has everything already.
    fn send(&self, lab: &Lab, system: &StorePath) -> Result<Option<String>, String> {
        if let Some(agent) = &self.agent {
            self.send_to_agent(agent, lab, system)?;
            return Ok(None);
        }
        let have = self.output("ls /wrath/store 2>/dev/null || true")?;
        let closure = wrath_build::chain::runtime_closure(lab, system)?;
        let missing = missing(&have, closure.iter().map(StorePath::hash));
        if missing.is_empty() {
            return Ok(None);
        }
        if !self.quiet {
            eprintln!("copying {} store paths to {}", missing.len(), self.name);
        }
        let mut tar = pack(lab, system, &closure, &missing)?;
        let stream = tar.stdout.take().expect("piped");
        // A directory only this user can write to, so nobody else on the machine can swap the
        // archive before root unpacks it.
        let sent = self
            .ssh()
            .arg(
                "sh -c 'dir=$(mktemp -d /var/tmp/wrath.XXXXXX) && \
                 cat > $dir/system.tar && echo $dir'",
            )
            .stdin(stream)
            .stderr(Stdio::inherit())
            .output()
            .map_err(|e| format!("cannot run ssh: {e}"))?;
        let packed = tar.wait().map_err(|e| format!("tar: {e}"))?;
        if !packed.success() || !sent.status.success() {
            return Err(format!("copying the system to {} failed", self.name));
        }
        sent_dir(&String::from_utf8_lossy(&sent.stdout)).map(Some)
    }

    /// Sends what the machine lacks of `system` to its agent, which puts it in the store.
    fn send_to_agent(
        &self,
        agent: &RefCell<Reached>,
        lab: &Lab,
        system: &StorePath,
    ) -> Result<(), String> {
        let closure = wrath_build::chain::runtime_closure(lab, system)?;
        let names: Vec<&str> = closure.iter().map(StorePath::hash).collect();
        let data = self.call(agent, &json!({ "verb": "have", "paths": names }))?;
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
        let sent = agent.borrow_mut().client.send(&mut stream);
        let packed = tar.wait().map_err(|e| format!("tar: {e}"))?;
        let sent = sent?;
        if !packed.success() {
            return Err(format!("copying the system to {} failed", self.name));
        }
        self.ended("send", sent)
    }

    /// Puts what was sent into the machine's store and switches it to `system` as `how` says,
    /// with the system's own wrath. Asks for a password when sudo wants one.
    fn switch(&self, sent: Option<&str>, system: &StorePath, how: Switch) -> Result<(), String> {
        if let Some(agent) = &self.agent {
            return self.operate(agent, apply_request(system, how), &mut |line| {
                self.say(line)
            });
        }
        if self.run_as_root(&switch_steps(sent, system, how))? {
            Ok(())
        } else {
            Err(format!("switching {} failed", self.name))
        }
    }

    /// Copies `built`, a system built here, to the machine and switches it as `how` says.
    pub fn switch_built(&self, built: &Path, how: Switch) -> Result<(), String> {
        let name = built
            .file_name()
            .ok_or("a generation has a name")?
            .to_string_lossy()
            .into_owned();
        let system = StorePath::from_hash(&name);
        let lab = Lab::new(crate::places::work());
        let sent = self.send(&lab, &system)?;
        self.switch(sent.as_deref(), &system, how)
    }

    /// Runs the running system's `wrath` with `args` on the machine as root, as `keep` and
    /// `rollback`.
    pub fn wrath_as_root(&self, args: &str) -> Result<(), String> {
        if let Some(agent) = &self.agent {
            let request = json!({ "verb": args });
            return if matches!(args, "keep" | "rollback") {
                self.operate(agent, request, &mut |line| self.say(line))
            } else {
                self.call(agent, &request).map(drop)
            };
        }
        self.wrath_over_ssh(args)
    }

    /// Runs the running system's `wrath` with `args`, quoted for a shell, as root over SSH.
    fn wrath_over_ssh(&self, args: &str) -> Result<(), String> {
        if self.run_as_root(&format!("/run/system/bin/wrath {args}"))? {
            Ok(())
        } else {
            Err(format!("`wrath {args}` on {} failed", self.name))
        }
    }

    /// Runs a command a module adds on the machine: `words` are its name and then its arguments,
    /// which the machine, who knows its commands, tells apart.
    pub fn command(&self, words: &[String]) -> Result<(), String> {
        if let Some(agent) = &self.agent {
            let request = json!({ "verb": "command", "words": words });
            return self.operate(agent, request, &mut |line| self.say(line));
        }
        // What it prints may be going to a file, where a terminal's password prompt doesn't belong.
        if !std::io::stdout().is_terminal() {
            self.hold_root()?;
        }
        self.wrath_over_ssh(&shell_words(words))
    }

    /// Runs a module's command on the machine, as [`Remote::command`] does, and returns what it
    /// prints. What it says of errors goes to the terminal.
    pub fn ask(&self, words: &[String]) -> Result<String, String> {
        let mut said = String::new();
        let mut keep = |line: &str| {
            said.push_str(line);
            said.push('\n');
        };
        if let Some(agent) = &self.agent {
            let request = json!({ "verb": "command", "words": words });
            self.operate(agent, request, &mut keep)?;
            return Ok(said);
        }
        if self.held.borrow().is_none() {
            self.hold_root()?;
        }
        let mut held = self.held.borrow_mut();
        let shell = held.as_mut().expect("hold_root opened it");
        let args = shell_words(words);
        if shell.run(&format!("/run/system/bin/wrath {args}"), &mut keep)? {
            Ok(said)
        } else {
            Err(format!("`wrath {}` on {} failed", short(words), self.name))
        }
    }

    /// Prints a line the machine said, unless quiet.
    fn say(&self, line: &str) {
        if !self.quiet {
            println!("{line}");
        }
    }

    /// Keeps a root shell open on the machine for what's run as root from now on, so sudo asks
    /// for a password once, here, rather than for each command.
    pub fn hold_root(&self) -> Result<(), String> {
        if self.agent.is_some() {
            return Ok(());
        }
        let (shell, password) = if self.output("id -u")?.trim() == "0" {
            ("sh", None)
        } else if self
            .ssh()
            .arg("sudo -n true")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            ("sudo -n sh", None)
        } else {
            let password = read_password(&format!("sudo password on {}: ", self.host_name()))?;
            // Checked first: a wrong password given to the shell's sudo would have it read the
            // commands that follow as more tries.
            if !self.sudo_accepts(&password)? {
                return Err(format!("sudo on {} didn't take the password", self.name));
            }
            ("sudo -S -p '' sh", Some(password))
        };
        let ssh = self.ssh_with(&["-o", "LogLevel=ERROR"]);
        let shell = RootShell::open(ssh, shell, password.as_deref())?;
        *self.held.borrow_mut() = Some(shell);
        Ok(())
    }

    /// Whether sudo on the machine takes `password`.
    fn sudo_accepts(&self, password: &str) -> Result<bool, String> {
        let mut child = self
            .ssh_with(&["-o", "LogLevel=ERROR"])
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

    /// Runs `steps` as root on the machine: in the held root shell, or else over SSH with a
    /// terminal, when there is one, so sudo can ask for a password. Whether they succeeded.
    fn run_as_root(&self, steps: &str) -> Result<bool, String> {
        if let Some(shell) = self.held.borrow_mut().as_mut() {
            return shell.run(steps, &mut |line| self.say(line));
        }
        let root = self.output("id -u")?.trim() == "0";
        // Only errors from ssh itself, not that the shared connection closed.
        let options: &[&str] = if std::io::stdin().is_terminal() {
            &["-t", "-o", "LogLevel=ERROR"]
        } else {
            &["-o", "LogLevel=ERROR"]
        };
        let mut command = self.ssh_with(options);
        if self.quiet {
            command.stdout(Stdio::null());
        }
        let status = command
            .arg(as_root(steps, root))
            .status()
            .map_err(|e| format!("cannot run ssh: {e}"))?;
        Ok(status.success())
    }
}

/// A root shell on the machine, held open over SSH. Each command it runs ends with a line of
/// its own that says how it went, which is how its end is told from what it prints.
struct RootShell {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// What the shell prints after each command, before its exit status.
const DONE: &str = "\u{1e}wrath-done ";

impl RootShell {
    /// Starts `shell` over `ssh`, giving `password` to sudo first when there is one.
    fn open(mut ssh: Command, shell: &str, password: Option<&str>) -> Result<Self, String> {
        let mut child = ssh
            .arg(shell)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run ssh: {e}"))?;
        let mut stdin = child.stdin.take().expect("piped");
        let stdout = BufReader::new(child.stdout.take().expect("piped"));
        if let Some(password) = password {
            writeln!(stdin, "{password}").map_err(|e| format!("ssh: {e}"))?;
        }
        let mut shell = Self {
            child,
            stdin,
            stdout,
        };
        if !shell.run("true", &mut |_| ())? {
            return Err("the root shell on the machine didn't start".into());
        }
        Ok(shell)
    }

    /// Runs `steps`, handing `out` each line they print. Whether they succeeded.
    fn run(&mut self, steps: &str, out: &mut dyn FnMut(&str)) -> Result<bool, String> {
        let closed = || "the root shell on the machine closed".to_owned();
        writeln!(self.stdin, "( {steps} ); printf '{DONE}%s\\n' $?").map_err(|_| closed())?;
        self.stdin.flush().map_err(|_| closed())?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.stdout.read_line(&mut line).map_err(|_| closed())? == 0 {
                return Err(closed());
            }
            if let Some(status) = line.trim_end().strip_prefix(DONE) {
                return Ok(status == "0");
            }
            out(line.trim_end_matches('\n'));
        }
    }
}

impl Drop for RootShell {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "exit");
        let _ = self.child.wait();
    }
}

/// Reads a password from the terminal without showing it.
pub(crate) fn read_password(prompt: &str) -> Result<String, String> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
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

fn say_how(how: &str) {
    if !SILENT.load(Ordering::Relaxed) {
        eprintln!("{how}");
    }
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

/// Opens a stream to the wrath agent on `name` through starmole, and checks it speaks the
/// protocol this wrath does.
fn open_agent(starmole: &[String], name: &str) -> Result<Reached, String> {
    let mut opened = Command::new(&starmole[0])
        .args(&starmole[1..])
        .args(["open", "--stdio", &format!("{name}/wrath")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run starmole: {e}"))?;
    let input = BufReader::new(opened.stdout.take().expect("piped"));
    let output = opened.stdin.take().expect("piped");
    let mut reached = Reached {
        client: Client::new(Box::new(input), Box::new(output)),
        opened: Some(opened),
        operations: false,
    };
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

/// The store paths of `closure` that aren't in `have`, as `ls /wrath/store` lists it.
fn missing<'a>(have: &str, closure: impl Iterator<Item = &'a str>) -> Vec<String> {
    let have: BTreeSet<&str> = have.lines().collect();
    closure
        .filter(|hash| !have.contains(hash))
        .map(str::to_owned)
        .collect()
}

/// The steps, run as root, that unpack `sent` into the store and switch to `system`.
fn switch_steps(sent: Option<&str>, system: &StorePath, how: Switch) -> String {
    let path = system.inside();
    let switch = match how {
        // `--automatic` runs on the machine itself, never through `--host`.
        Switch::Apply | Switch::Automatic => format!("{path}/bin/wrath apply --yes {path}"),
        Switch::Boot => format!("{path}/bin/wrath apply --boot --yes {path}"),
        Switch::Try(seconds) => format!("{path}/bin/wrath try --yes --for {seconds}s {path}"),
        Switch::TryBoot => format!("{path}/bin/wrath try --boot --yes {path}"),
    };
    let switch = if crate::guard::skipped() {
        format!("{switch} --no-guards")
    } else {
        switch
    };
    let switch = match crate::config_from::get() {
        Some(from) => format!("{switch} --config-from {}", from.to_arg()),
        None => switch,
    };
    // Unpacked beside the store, on its filesystem, and renamed in one path at a time, so an
    // interrupted copy never leaves a partial path under a name `send` would take as complete,
    // and the store holds nothing else. The records of the builds come after every path is in.
    match sent {
        Some(dir) => format!(
            "staged=$(mktemp -d /wrath/incoming.XXXXXX) && tar -C $staged -xf {dir}/system.tar && \
             for path in $staged/store/*; do \
             test -e /wrath/store/${{path##*/}} || mv $path /wrath/store/ || exit; \
             done && for kind in fixed refs listings described actions e2e/objects builds; do \
             test -d $staged/$kind || continue; mkdir -p /wrath/work/$kind || exit; \
             for record in $staged/$kind/*; do \
             test -e /wrath/work/$kind/${{record##*/}} || mv $record /wrath/work/$kind/ || exit; \
             done; done && rm -rf $staged {dir} && {switch}"
        ),
        None => switch,
    }
}

/// `steps` as one command that runs them as root, through sudo unless `root` already.
fn as_root(steps: &str, root: bool) -> String {
    let sudo = if root { "" } else { "sudo " };
    format!("{sudo}sh -c {}", in_quotes(steps))
}

/// `words` as a shell reads each back as it is.
fn shell_words(words: &[String]) -> String {
    let words: Vec<String> = words.iter().map(|word| in_quotes(word)).collect();
    words.join(" ")
}

/// A command's name and arguments for a message, without the long ones, such as a request.
fn short(words: &[String]) -> String {
    let shown = words
        .iter()
        .map(|word| if word.len() > 60 { "…" } else { word });
    shown.collect::<Vec<_>>().join(" ")
}

fn in_quotes(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The directory `send` made on the machine, from what it printed.
fn sent_dir(printed: &str) -> Result<String, String> {
    let dir = printed.trim_end();
    let suffix = dir.strip_prefix("/var/tmp/wrath.").unwrap_or_default();
    if suffix.is_empty() || !suffix.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!(
            "the machine made an unexpected directory for the copy: {dir:?}"
        ));
    }
    Ok(dir.to_owned())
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
    // sudo asks now, while someone's there to answer, rather than after the build and the copy.
    remote.hold_root()?;
    let built = generations::build_generation(&model, false)?;
    remote.switch_built(&built, how)?;
    if let Some(note) = running.and(plan.tier()).and_then(generations::full_effect) {
        println!("{note}");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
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
        let mut remote = Remote::new("w-01@here").unwrap().quietly();
        let client = Client::new(
            Box::new(BufReader::new(ours.try_clone().unwrap())) as Box<dyn BufRead>,
            Box::new(ours) as Box<dyn Write>,
        );
        remote.agent = Some(RefCell::new(Reached {
            client,
            opened: None,
            operations: true,
        }));
        (root, remote)
    }

    #[test]
    fn through_the_agent_the_machine_says_what_it_runs_and_its_role_without_ssh() {
        let (_root, remote) = reached(0);
        assert_eq!(remote.running_model().unwrap(), Some(Model::default()));
        assert_eq!(remote.given().unwrap().role.as_deref(), Some("server"));
        assert_eq!(remote.running_built_from().unwrap(), None);
        assert!(remote.unfinished().unwrap().is_none());
        remote.hold_root().unwrap();
        assert_eq!(remote.wrath_as_root("keep"), Ok(()));
    }

    #[test]
    fn what_fails_through_the_agent_says_which_machine_it_failed_on() {
        let (_root, remote) = reached(1);
        assert_eq!(
            remote.wrath_as_root("rollback"),
            Err("`rollback` on w-01@here failed".into())
        );
        assert_eq!(
            remote.wrath_as_root("shell"),
            Err("w-01@here: there's no verb `shell`".into())
        );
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
        fs::write(
            &fake,
            "#!/bin/sh\necho 'unknown peer \"w-09\"' >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let starmole = [fake.to_string_lossy().into_owned()];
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
    fn only_what_the_machine_lacks_is_sent() {
        let have = "aaa\nccc\n.system\n";
        assert_eq!(
            missing(have, ["aaa", "bbb", "ccc", "ddd"].into_iter()),
            ["bbb", "ddd"]
        );
        assert!(missing(have, ["aaa"].into_iter()).is_empty());
    }

    #[test]
    fn the_machine_switches_with_the_new_systems_wrath() {
        let system = StorePath::from_hash("abc");
        assert_eq!(
            as_root(
                &switch_steps(Some("/var/tmp/wrath.Ab12"), &system, Switch::Apply),
                true
            ),
            "sh -c 'staged=$(mktemp -d /wrath/incoming.XXXXXX) && \
             tar -C $staged -xf /var/tmp/wrath.Ab12/system.tar && \
             for path in $staged/store/*; do \
             test -e /wrath/store/${path##*/} || mv $path /wrath/store/ || exit; \
             done && for kind in fixed refs listings described actions e2e/objects builds; do \
             test -d $staged/$kind || continue; mkdir -p /wrath/work/$kind || exit; \
             for record in $staged/$kind/*; do \
             test -e /wrath/work/$kind/${record##*/} || mv $record /wrath/work/$kind/ || exit; \
             done; done && rm -rf $staged /var/tmp/wrath.Ab12 && \
             /wrath/store/abc/bin/wrath apply --yes /wrath/store/abc'"
        );
        assert_eq!(
            as_root(&switch_steps(None, &system, Switch::Try(60)), false),
            "sudo sh -c '/wrath/store/abc/bin/wrath try --yes --for 60s /wrath/store/abc'"
        );
    }

    #[test]
    fn a_modules_command_reaches_the_machine_word_for_word() {
        let (_root, remote) = reached(0);
        let refused = remote.command(&["kube".into(), "status".into()]);
        assert_eq!(
            refused,
            Err("w-01@here: there's no command `kube status` here".into())
        );

        // Over SSH, where two shells read it on the way: the one ssh starts, and root's.
        let dir = tempfile::tempdir().unwrap();
        let steps = format!(
            "printf '%s,' {} > {}/said",
            shell_words(&["a b".into(), "it's; $HOME".into()]),
            dir.path().display()
        );
        let root_shell = as_root(&steps, true);
        let ran = Command::new("sh").arg("-c").arg(root_shell).status();
        assert!(ran.unwrap().success());
        let said = fs::read_to_string(dir.path().join("said")).unwrap();
        assert_eq!(said, "a b,it's; $HOME,");
    }

    #[test]
    fn a_held_shell_runs_one_command_after_another_and_says_how_each_went() {
        let mut sh = Command::new("sh");
        sh.arg("-c");
        let mut shell = RootShell::open(sh, "sh", None).unwrap();
        assert_eq!(shell.run("echo noise; true", &mut |_| ()), Ok(true));
        assert_eq!(shell.run("false", &mut |_| ()), Ok(false));
        assert_eq!(shell.run("exit 3", &mut |_| ()), Ok(false));
        assert_eq!(
            shell.run("printf '%s\\n' still here", &mut |_| ()),
            Ok(true)
        );
    }

    #[test]
    fn only_a_fresh_directory_from_mktemp_is_taken_as_what_was_sent() {
        assert_eq!(
            sent_dir("/var/tmp/wrath.Ab12\n"),
            Ok("/var/tmp/wrath.Ab12".to_owned())
        );
        for printed in [
            "",
            "/var/tmp/wrath.",
            "/var/tmp/wrath.a b",
            "/tmp/x",
            "/var/tmp/wrath.a;rm",
        ] {
            assert!(sent_dir(printed).is_err(), "{printed:?}");
        }
    }
}
