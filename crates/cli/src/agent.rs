//! `wrath agent`: the machine's wrath answering requests on a stream, its standard input and
//! output, for whatever opened it: `ssh NAME sudo wrath agent`, or a starmole service socket.
//!
//! The protocol, `wrath/agent/1`, is JSON lines. The caller sends a request, `{"verb": ...}` with
//! the verb's fields, and reads back lines of output, `{"out": ...}` and `{"err": ...}`, and data,
//! `{"data": ...}`, until `{"exit": N}`, with an `error` when the agent itself refused or failed.
//! Requests follow one another until the caller closes the stream. `send` is followed by the
//! archive in chunks, each a line with its length and then that many bytes, and a `0` line last.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use serde_json::{Value, json};
use wrath_build::store::{STORE_DIR, is_entry};

use crate::activate::Unfinished;

pub const PROTOCOL: &str = "wrath/agent/1";

/// Where the configuration says who may do what through the agent, `[agent] allow`.
const ALLOW_FILE: &str = "etc/wrath/agent.json";

/// The verbs that only read.
const READING: &[&str] = &["facts", "status", "have", "logs"];
/// The verbs that change the machine.
const CHANGING: &[&str] = &["send", "apply", "keep", "rollback", "reboot"];

/// The build records that come with sent store paths, kept beside the store.
const RECORDS: &[&str] = &["fixed", "refs", "hints", "actions", "e2e/objects", "builds"];

/// What opened the stream, and so who's calling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Front {
    /// Root on the machine, as `sudo wrath agent` over SSH is: everything is allowed.
    Root,
    /// A starmole service with `identity = true`: its first line says which machine calls.
    Starmole,
}

/// Who's calling, as the front says.
#[derive(Debug, Default)]
struct Caller {
    root: bool,
    node: String,
    name: String,
    tags: Vec<String>,
    user: Option<String>,
    groups: Vec<String>,
}

impl Caller {
    /// starmole's identity line: the calling machine's certificate.
    fn from_identity(line: &str) -> Result<Self, String> {
        let value: Value =
            serde_json::from_str(line).map_err(|e| format!("the identity line: {e}"))?;
        let text = |key: &str| value[key].as_str().map(str::to_owned);
        Ok(Self {
            root: false,
            node: text("node").ok_or("the identity line names no node")?,
            name: text("name").unwrap_or_default(),
            tags: strings(&value["tags"]),
            user: text("user"),
            groups: strings(&value["groups"]),
        })
    }

    /// Whether `from`, as a rule says it (`tag:admin`, `group:ops`, `user:NAME`, `name:NAME`,
    /// `node:ID`), is this caller.
    fn is(&self, from: &str) -> bool {
        match from.split_once(':') {
            Some(("tag", tag)) => self.tags.iter().any(|t| t == tag),
            Some(("group", group)) => self.groups.iter().any(|g| g == group),
            Some(("user", user)) => self.user.as_deref() == Some(user),
            Some(("name", name)) => !self.name.is_empty() && self.name == name,
            Some(("node", node)) => self.node == node,
            _ => false,
        }
    }

    fn describe(&self) -> String {
        if self.root {
            return if self.name.is_empty() {
                "root".into()
            } else {
                self.name.clone()
            };
        }
        let name = if self.name.is_empty() {
            &self.node
        } else {
            &self.name
        };
        match &self.user {
            Some(user) => format!("{name} ({user})"),
            None => name.clone(),
        }
    }
}

/// One rule of `[agent] allow`.
#[derive(Debug)]
struct Rule {
    from: String,
    verbs: Vec<String>,
}

fn read_rules(root: &Path) -> Result<Vec<Rule>, String> {
    let path = root.join(ALLOW_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let rules = value["allow"].as_array().into_iter().flatten();
    Ok(rules
        .map(|rule| Rule {
            from: rule["from"].as_str().unwrap_or_default().to_owned(),
            verbs: strings(&rule["verbs"]),
        })
        .collect())
}

/// The strings in a JSON array, skipping anything else; none when it isn't an array.
fn strings(value: &Value) -> Vec<String> {
    let items = value.as_array().into_iter().flatten();
    items
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// The machine's wrath serving one stream.
struct Agent {
    /// `/`, or a directory standing in for it in tests.
    root: PathBuf,
    caller: Caller,
    rules: Vec<Rule>,
}

/// Serves requests from `input` until it closes, answering on `output`. The machine is at
/// `root`, `/` but in tests.
pub fn serve(
    root: &Path,
    front: Front,
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
) -> Result<(), String> {
    let caller = match front {
        // Over SSH, sudo says whose login it was.
        Front::Root => Caller {
            root: true,
            name: std::env::var("SUDO_USER").unwrap_or_default(),
            ..Caller::default()
        },
        Front::Starmole => {
            let mut line = String::new();
            input
                .read_line(&mut line)
                .map_err(|e| format!("reading who calls: {e}"))?;
            Caller::from_identity(line.trim_end())?
        }
    };
    let agent = Agent {
        root: root.to_owned(),
        rules: if caller.root {
            Vec::new()
        } else {
            read_rules(root)?
        },
        caller,
    };
    let mut out = Out::new(output);
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) => return Err(format!("reading a request: {e}")),
        }
        if line.trim().is_empty() {
            continue;
        }
        let (exit, error) = match serde_json::from_str::<Value>(&line) {
            Ok(request) => agent.answer(&request, &mut input, &mut out),
            Err(e) => (2, Some(format!("not a request: {e}"))),
        };
        out.done(exit, error);
    }
}

impl Agent {
    /// Answers `request`, returning its exit status and what went wrong when the agent itself
    /// refused or failed.
    fn answer(
        &self,
        request: &Value,
        input: &mut impl BufRead,
        out: &mut Out,
    ) -> (i32, Option<String>) {
        let verb = request["verb"].as_str().unwrap_or_default();
        if verb != "hello" {
            if !READING.contains(&verb) && !CHANGING.contains(&verb) {
                return (2, Some(format!("there's no verb `{verb}`")));
            }
            if !self.allows(verb) {
                self.log(verb, "refused");
                return (1, Some(self.refusal(verb)));
            }
        }
        self.log(verb, "");
        let answered = match verb {
            "hello" => {
                let verbs: Vec<&str> = READING
                    .iter()
                    .chain(CHANGING)
                    .copied()
                    .filter(|verb| self.allows(verb))
                    .collect();
                out.data(json!({ "protocol": PROTOCOL, "verbs": verbs }));
                Ok(0)
            }
            "facts" => {
                out.data(self.facts());
                Ok(0)
            }
            "status" => Ok(out.run(self.wrath().args(["status", "--json"]))),
            "have" => self.have(request).map(|missing| {
                out.data(json!({ "missing": missing }));
                0
            }),
            "send" => {
                let mut chunks = Chunks::new(input);
                let received = self.receive(&mut chunks);
                // An archive ends before its padding does: read up to the last chunk.
                let rest = io::copy(&mut chunks, &mut io::sink()).map_err(|e| e.to_string());
                received.and(rest).map(|_| 0)
            }
            "apply" => self.apply(request).map(|mut command| out.run(&mut command)),
            "keep" => Ok(out.run(self.wrath().arg("keep"))),
            "rollback" => {
                let mut command = self.wrath();
                command.arg("rollback");
                if let Some(number) = request["generation"].as_u64() {
                    command.arg(number.to_string());
                }
                Ok(out.run(&mut command))
            }
            // Followed logs never end by themselves, so they end when the caller goes.
            "logs" => self
                .logs(request)
                .map(|mut command| out.run_while_heard(&mut command)),
            "reboot" => {
                let how = if request["soft"].as_bool() == Some(true) {
                    "soft-reboot"
                } else {
                    "reboot"
                };
                Ok(out.run(self.systemd("systemctl").arg(how)))
            }
            _ => unreachable!("checked above"),
        };
        match answered {
            Ok(exit) => (exit, None),
            Err(error) => (1, Some(error)),
        }
    }

    fn allows(&self, verb: &str) -> bool {
        self.caller.root
            || self.rules.iter().any(|rule| {
                self.caller.is(&rule.from)
                    && rule
                        .verbs
                        .iter()
                        .any(|allowed| allowed == "*" || allowed == verb)
            })
    }

    fn refusal(&self, verb: &str) -> String {
        let from = if self.caller.name.is_empty() {
            format!("node:{}", self.caller.node)
        } else {
            format!("name:{}", self.caller.name)
        };
        format!(
            "{} may not `{verb}` here; the machine's configuration allows it with \
             `[agent] allow = [{{ from = \"{from}\", verbs = [\"{verb}\"] }}]`",
            self.caller.describe()
        )
    }

    /// Says in the journal who asked for what, when the agent runs as a service.
    fn log(&self, verb: &str, how: &str) {
        if !self.caller.root {
            let how = if how.is_empty() {
                String::new()
            } else {
                format!(": {how}")
            };
            eprintln!("{} asked for {verb}{how}", self.caller.describe());
        }
    }

    fn path(&self, absolute: &str) -> PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }

    /// The running system's wrath.
    fn wrath(&self) -> Command {
        self.wrath_at(self.path("/run/system/bin/wrath"))
    }

    /// The wrath at `program`, told who asked for what it does.
    fn wrath_at(&self, program: PathBuf) -> Command {
        let mut command = Command::new(program);
        command.env(crate::switching::CALLER, self.caller.describe());
        command
    }

    /// One of the running system's systemd tools.
    fn systemd(&self, tool: &str) -> Command {
        Command::new(self.path(&format!("/run/system/systemd/bin/{tool}")))
    }

    fn read(&self, absolute: &str) -> Option<String> {
        fs::read_to_string(self.path(absolute))
            .ok()
            .filter(|text| !text.trim().is_empty())
    }

    /// What a caller needs to plan for the machine: what it recorded about itself, the model it
    /// runs and what that was built from, and an unfinished switch with the model it started
    /// from.
    fn facts(&self) -> Value {
        let running = fs::canonicalize(self.path("/run/system")).ok();
        let unfinished = Unfinished::of_running(&self.root);
        let from_model = unfinished
            .as_ref()
            .and_then(|unfinished| unfinished.from.as_deref())
            .and_then(|from| self.store_entry(from))
            .and_then(|entry| self.read(&format!("{STORE_DIR}/{entry}/etc/wrath/model.json")));
        json!({
            "protocol": PROTOCOL,
            "machine": self.read(crate::machine::MACHINE_FILE),
            "running": running.map(|path| path.display().to_string()),
            "model": self.read(&format!("/run/system/{}", crate::switching::MODEL)),
            "built_from": self.read(&format!("/run/system/{}", wrath_build::graph::PACKAGE_KEYS)),
            "unfinished": unfinished.map(|unfinished| json!({
                "error": unfinished.error,
                "from_model": from_model,
            })),
        })
    }

    /// The name of `path` in the store, when it's a path there.
    fn store_entry(&self, path: &Path) -> Option<String> {
        let name = path.strip_prefix(self.path(STORE_DIR)).ok()?.to_str()?;
        is_entry(name).then(|| name.to_owned())
    }

    /// Of the store paths a request names, the ones the machine lacks.
    fn have(&self, request: &Value) -> Result<Vec<String>, String> {
        let store = self.path(STORE_DIR);
        let names = request["paths"].as_array().ok_or("`have` lists `paths`")?;
        let mut missing = Vec::new();
        for name in names {
            let name = name.as_str().filter(|name| is_entry(name));
            let name = name.ok_or("`have` lists store paths by name")?;
            if !store.join(name).exists() {
                missing.push(name.to_owned());
            }
        }
        Ok(missing)
    }

    /// Unpacks an archive of store paths and their build records beside the store, then moves
    /// them in one path at a time, so an interrupted copy never leaves a partial path under a
    /// name `have` would take as complete. The records come after every path is in.
    fn receive(&self, archive: &mut impl Read) -> Result<(), String> {
        let wrath = self.path("/wrath");
        let staged = tempfile::Builder::new()
            .prefix("incoming.")
            .tempdir_in(&wrath)
            .map_err(|e| format!("{}: {e}", wrath.display()))?;
        let mut unpacking = tar::Archive::new(archive);
        unpacking.set_preserve_permissions(true);
        unpacking.set_preserve_mtime(true);
        unpacking.set_overwrite(false);
        unpacking
            .unpack(staged.path())
            .map_err(|e| format!("unpacking what was sent: {e}"))?;
        let store = self.path(STORE_DIR);
        move_new(&staged.path().join("store"), &store, is_entry)?;
        for kind in RECORDS {
            move_new(
                &staged.path().join(kind),
                &self.path(&format!("/wrath/work/{kind}")),
                |_| true,
            )?;
        }
        Ok(())
    }

    /// The command that switches to a system in the store, with that system's own wrath.
    fn apply(&self, request: &Value) -> Result<Command, String> {
        let name = request["system"]
            .as_str()
            .filter(|name| is_entry(name))
            .ok_or("`apply` names a system in the store")?;
        let system = self.path(STORE_DIR).join(name);
        let wrath = system.join("bin/wrath");
        if !wrath.is_file() {
            return Err(format!(
                "{name} isn't a system in the store here; send it first"
            ));
        }
        let mut command = self.wrath_at(wrath);
        match request["how"].as_str().unwrap_or("now") {
            "now" => command.args(["apply", "--yes"]),
            "boot" => command.args(["apply", "--boot", "--yes"]),
            "try" => {
                let seconds = request["seconds"]
                    .as_u64()
                    .ok_or("a `try` says its `seconds`")?;
                command
                    .args(["try", "--yes", "--for"])
                    .arg(format!("{seconds}s"))
            }
            "try-boot" => command.args(["try", "--boot", "--yes"]),
            how => return Err(format!("there's no way to apply `{how}`")),
        };
        // The switch is to the path as the machine names it.
        command.arg(format!("{STORE_DIR}/{name}"));
        if let Some(from) = request["config_from"].as_str() {
            crate::config_from::ConfigFrom::from_arg(from)
                .ok_or("`config_from` isn't one wrath wrote")?;
            command.args(["--config-from", from]);
        }
        Ok(command)
    }

    /// The journal, for a unit or a boot.
    fn logs(&self, request: &Value) -> Result<Command, String> {
        let mut command = self.systemd("journalctl");
        command.args(["--no-pager", "--output=short-iso"]);
        if let Some(unit) = request["unit"].as_str() {
            let allowed = |c: char| c.is_ascii_alphanumeric() || "@._-:\\".contains(c);
            if unit.is_empty() || unit.starts_with('-') || !unit.chars().all(allowed) {
                return Err(format!("`{unit}` isn't a unit's name"));
            }
            command.arg(format!("--unit={unit}"));
        }
        if let Some(boot) = request["boot"].as_i64() {
            command.arg(format!("--boot={boot}"));
        }
        let lines = request["lines"].as_u64().unwrap_or(200);
        command.arg(format!("--lines={lines}"));
        if request["follow"].as_bool() == Some(true) {
            command.arg("--follow");
        }
        Ok(command)
    }
}

/// Moves what's in `from` that `into` lacks into it, by rename, taking only names `wanted`.
fn move_new(from: &Path, into: &Path, wanted: impl Fn(&str) -> bool) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(from) else {
        return Ok(());
    };
    fs::create_dir_all(into).map_err(|e| format!("{}: {e}", into.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", from.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| wanted(name)) else {
            return Err(format!(
                "what was sent has {name:?}, which doesn't belong there"
            ));
        };
        let target = into.join(name);
        if !target.exists() {
            fs::rename(entry.path(), &target).map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }
    Ok(())
}

/// The archive `send` is followed by, read from its chunks.
struct Chunks<'a, R> {
    input: &'a mut R,
    left: usize,
    ended: bool,
}

impl<'a, R: BufRead> Chunks<'a, R> {
    fn new(input: &'a mut R) -> Self {
        Self {
            input,
            left: 0,
            ended: false,
        }
    }
}

impl<R: BufRead> Read for Chunks<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 && !self.ended {
            let mut line = String::new();
            self.input.read_line(&mut line)?;
            self.left = line.trim().parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, format!("not a chunk: {line:?}"))
            })?;
            self.ended = self.left == 0;
        }
        if self.ended {
            return Ok(0);
        }
        let wanted = buf.len().min(self.left);
        let read = self.input.read(&mut buf[..wanted])?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= read;
        Ok(read)
    }
}

/// The caller's end of the stream. Once the caller has gone, nothing more is written, but what
/// runs still runs to its end: a switch stopped halfway, because whoever started it closed the
/// connection, is worse than one nobody watches finish.
struct Out {
    lines: mpsc::Sender<Value>,
    writer: Option<std::thread::JoinHandle<()>>,
    /// Set once writing to the caller failed.
    gone: Arc<AtomicBool>,
}

impl Out {
    fn new(output: impl Write + Send + 'static) -> Self {
        let (lines, received) = mpsc::channel::<Value>();
        let gone = Arc::new(AtomicBool::new(false));
        let noticed = Arc::clone(&gone);
        let writer = std::thread::spawn(move || {
            let mut output = io::BufWriter::new(output);
            for line in received {
                if noticed.load(Ordering::Relaxed) {
                    continue;
                }
                // Each line goes out as it comes: logs that are followed come slowly.
                if writeln!(output, "{line}")
                    .and_then(|()| output.flush())
                    .is_err()
                {
                    noticed.store(true, Ordering::Relaxed);
                }
            }
        });
        Self {
            lines,
            writer: Some(writer),
            gone,
        }
    }

    fn send(&self, line: Value) {
        let _ = self.lines.send(line);
    }

    fn data(&self, data: Value) {
        self.send(json!({ "data": data }));
    }

    fn done(&self, exit: i32, error: Option<String>) {
        match error {
            Some(error) => self.send(json!({ "exit": exit, "error": error })),
            None => self.send(json!({ "exit": exit })),
        }
    }

    /// Runs `command`, passing on what it prints as it prints it, and returns its exit status.
    fn run(&self, command: &mut Command) -> i32 {
        self.run_and(command, false)
    }

    /// As [`Out::run`], but stops `command` once the caller is gone.
    fn run_while_heard(&self, command: &mut Command) -> i32 {
        self.run_and(command, true)
    }

    fn run_and(&self, command: &mut Command, while_heard: bool) -> i32 {
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                let program = command.get_program().to_string_lossy().into_owned();
                self.send(json!({ "err": format!("cannot run {program}: {e}") }));
                return 127;
            }
        };
        let pass = |stream: Box<dyn Read + Send>, key: &'static str| {
            let lines = self.lines.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let _ = lines.send(json!({ key: line }));
                }
            })
        };
        let stdout = pass(Box::new(child.stdout.take().expect("piped")), "out");
        let stderr = pass(Box::new(child.stderr.take().expect("piped")), "err");
        if while_heard {
            while matches!(child.try_wait(), Ok(None)) {
                if self.gone.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
        let _ = stdout.join();
        let _ = stderr.join();
        child.wait().map_or(1, |status| status.code().unwrap_or(1))
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let (lines, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.lines, lines));
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// A line the agent sends back before the request's end.
#[derive(Debug, PartialEq)]
#[cfg_attr(not(test), expect(dead_code, reason = "--host calls agents next"))]
pub enum Said {
    Out(String),
    Err(String),
    Data(Value),
}

/// How a request ended.
#[derive(Debug, PartialEq)]
#[cfg_attr(not(test), expect(dead_code, reason = "--host calls agents next"))]
pub struct Ended {
    pub exit: i32,
    pub error: Option<String>,
}

/// The calling end: requests to an agent over a stream, as `--host` sends them.
#[cfg_attr(not(test), expect(dead_code, reason = "--host calls agents next"))]
pub struct Client<R, W> {
    input: R,
    output: W,
}

#[cfg_attr(not(test), expect(dead_code, reason = "--host calls agents next"))]
impl<R: BufRead, W: Write> Client<R, W> {
    pub fn new(input: R, output: W) -> Self {
        Self { input, output }
    }

    /// Sends `request` and hands each line said back to `each`, until the request ends.
    pub fn call(&mut self, request: &Value, each: impl FnMut(Said)) -> Result<Ended, String> {
        self.request(request)?;
        self.output.flush().map_err(gone)?;
        self.replies(each)
    }

    /// Sends `archive` for the agent to put in the store, as `send`.
    pub fn send(&mut self, archive: &mut impl Read) -> Result<Ended, String> {
        self.request(&json!({ "verb": "send" }))?;
        let mut buf = vec![0; 1 << 16];
        loop {
            let read = archive
                .read(&mut buf)
                .map_err(|e| format!("the archive: {e}"))?;
            writeln!(self.output, "{read}").map_err(gone)?;
            if read == 0 {
                break;
            }
            self.output.write_all(&buf[..read]).map_err(gone)?;
        }
        self.output.flush().map_err(gone)?;
        self.replies(|_| {})
    }

    fn request(&mut self, request: &Value) -> Result<(), String> {
        writeln!(self.output, "{request}").map_err(gone)
    }

    fn replies(&mut self, mut each: impl FnMut(Said)) -> Result<Ended, String> {
        let mut line = String::new();
        loop {
            line.clear();
            if self.input.read_line(&mut line).map_err(gone)? == 0 {
                return Err("the agent closed the connection".into());
            }
            let reply: Value = serde_json::from_str(&line)
                .map_err(|e| format!("the agent said something unexpected: {e}"))?;
            if let Some(exit) = reply["exit"].as_i64() {
                return Ok(Ended {
                    exit: i32::try_from(exit).unwrap_or(1),
                    error: reply["error"].as_str().map(str::to_owned),
                });
            }
            let text = |key: &str| reply[key].as_str().map(str::to_owned);
            if let Some(out) = text("out") {
                each(Said::Out(out));
            } else if let Some(err) = text("err") {
                each(Said::Err(err));
            } else if let Some(data) = reply.get("data") {
                each(Said::Data(data.clone()));
            }
        }
    }
}

#[cfg_attr(not(test), expect(dead_code, reason = "--host calls agents next"))]
fn gone(e: io::Error) -> String {
    format!("the connection to the agent: {e}")
}

/// `wrath agent`: serves its standard input and output.
pub fn run(front: Front) -> Result<std::process::ExitCode, String> {
    if !rustix::process::geteuid().is_root() {
        return Err("the agent runs as root".into());
    }
    let input = BufReader::new(io::stdin());
    serve(Path::new("/"), front, input, io::stdout())?;
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;

    const SYSTEM: &str = "0123456789abcdef0123456789abcdef01234567-system";

    /// A machine at a temporary root whose running wrath prints its arguments and a line on
    /// stderr, and exits with 3.
    fn machine() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let system = root
            .path()
            .join("wrath/store")
            .join("0".repeat(40) + "-running");
        fake_wrath(&system, 3);
        fs::create_dir_all(root.path().join("run")).unwrap();
        std::os::unix::fs::symlink(&system, root.path().join("run/system")).unwrap();
        fs::create_dir_all(system.join("etc/wrath")).unwrap();
        fs::write(system.join("etc/wrath/model.json"), "{\"the\":\"model\"}").unwrap();
        root
    }

    fn fake_wrath(system: &Path, exit: i32) {
        let bin = system.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let wrath = bin.join("wrath");
        fs::write(
            &wrath,
            format!("#!/bin/sh\necho \"$0 $*\"\necho said on stderr >&2\nexit {exit}\n"),
        )
        .unwrap();
        fs::set_permissions(&wrath, fs::Permissions::from_mode(0o755)).unwrap();
    }

    type Connected = Client<BufReader<UnixStream>, UnixStream>;

    /// A client connected to an agent serving the machine at `root`, sent `identity` first when
    /// there is one.
    fn connect(root: &Path, front: Front, identity: Option<Value>) -> Connected {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let root = root.to_owned();
        let output = theirs.try_clone().unwrap();
        std::thread::spawn(move || serve(&root, front, BufReader::new(theirs), output));
        let mut writer = ours.try_clone().unwrap();
        if let Some(identity) = identity {
            writeln!(writer, "{identity}").unwrap();
        }
        Client::new(BufReader::new(ours), writer)
    }

    fn call(client: &mut Connected, request: Value) -> (Vec<Said>, Ended) {
        let mut said = Vec::new();
        let ended = client.call(&request, |line| said.push(line)).unwrap();
        (said, ended)
    }

    fn laptop(tags: &[&str], groups: &[&str]) -> Option<Value> {
        Some(json!({
            "node": "abcd", "name": "laptop", "tags": tags, "user": "mr9k", "groups": groups,
        }))
    }

    fn allow(root: &Path, rules: Value) {
        fs::create_dir_all(root.join("etc/wrath")).unwrap();
        fs::write(root.join(ALLOW_FILE), json!({ "allow": rules }).to_string()).unwrap();
    }

    #[test]
    fn what_the_running_wrath_prints_comes_back_as_it_goes_with_its_exit_status() {
        let root = machine();
        let mut client = connect(root.path(), Front::Root, None);
        let (said, ended) = call(&mut client, json!({ "verb": "status" }));
        let wrath = root.path().join("run/system/bin/wrath");
        // Each stream comes in order, but the two can interleave either way.
        assert_eq!(said.len(), 2);
        assert!(said.contains(&Said::Out(format!("{} status --json", wrath.display()))));
        assert!(said.contains(&Said::Err("said on stderr".into())));
        assert_eq!(
            ended,
            Ended {
                exit: 3,
                error: None
            }
        );
        // The stream stays open for the next request.
        let (_, ended) = call(&mut client, json!({ "verb": "keep" }));
        assert_eq!(ended.exit, 3);
    }

    #[test]
    fn a_caller_may_do_what_a_rule_for_its_machine_allows_and_is_told_what_would_allow_more() {
        let root = machine();
        allow(
            root.path(),
            json!([
                { "from": "group:ops", "verbs": ["status", "facts"] },
                { "from": "tag:admin", "verbs": ["*"] },
            ]),
        );
        let mut ops = connect(root.path(), Front::Starmole, laptop(&[], &["ops"]));
        assert_eq!(call(&mut ops, json!({ "verb": "status" })).1.exit, 3);
        let (said, ended) = call(&mut ops, json!({ "verb": "keep" }));
        assert!(said.is_empty());
        assert_eq!(
            ended.error.as_deref(),
            Some(
                "laptop (mr9k) may not `keep` here; the machine's configuration allows it with \
                 `[agent] allow = [{ from = \"name:laptop\", verbs = [\"keep\"] }]`"
            )
        );
        let (said, _) = call(&mut ops, json!({ "verb": "hello" }));
        assert_eq!(
            said,
            [Said::Data(
                json!({ "protocol": PROTOCOL, "verbs": ["facts", "status"] })
            )]
        );

        let mut admin = connect(root.path(), Front::Starmole, laptop(&["admin"], &[]));
        assert_eq!(call(&mut admin, json!({ "verb": "keep" })).1.exit, 3);

        let mut nobody = connect(root.path(), Front::Starmole, laptop(&["dev"], &["dev"]));
        assert_eq!(call(&mut nobody, json!({ "verb": "status" })).1.exit, 1);
    }

    #[test]
    fn without_rules_a_calling_machine_may_do_nothing() {
        let root = machine();
        let mut client = connect(root.path(), Front::Starmole, laptop(&["admin"], &["ops"]));
        let (said, _) = call(&mut client, json!({ "verb": "hello" }));
        assert_eq!(
            said,
            [Said::Data(json!({ "protocol": PROTOCOL, "verbs": [] }))]
        );
        assert_eq!(call(&mut client, json!({ "verb": "facts" })).1.exit, 1);
    }

    #[test]
    fn a_starmole_stream_without_an_identity_line_is_not_served() {
        let root = machine();
        let (theirs, mut ours) = UnixStream::pair().unwrap();
        writeln!(ours, "{{\"verb\":\"status\"}}").unwrap();
        let output = theirs.try_clone().unwrap();
        let served = serve(root.path(), Front::Starmole, BufReader::new(theirs), output);
        assert_eq!(served, Err("the identity line names no node".into()));
    }

    #[test]
    fn an_unknown_verb_or_a_line_that_isnt_a_request_is_refused_and_the_stream_goes_on() {
        let root = machine();
        let mut client = connect(root.path(), Front::Root, None);
        let (_, ended) = call(&mut client, json!({ "verb": "shell" }));
        assert_eq!(
            ended,
            Ended {
                exit: 2,
                error: Some("there's no verb `shell`".into())
            }
        );
        let (said, _) = call(&mut client, json!({ "verb": "hello" }));
        assert_eq!(said.len(), 1);
    }

    #[test]
    fn facts_are_the_model_that_runs_and_the_system_it_is() {
        let root = machine();
        let mut client = connect(root.path(), Front::Root, None);
        let (said, _) = call(&mut client, json!({ "verb": "facts" }));
        let [Said::Data(facts)] = said.as_slice() else {
            panic!("{said:?}")
        };
        assert_eq!(facts["model"], "{\"the\":\"model\"}");
        assert!(facts["running"].as_str().unwrap().ends_with("-running"));
        assert_eq!(facts["machine"], Value::Null);
        assert_eq!(facts["unfinished"], Value::Null);
    }

    /// An archive as `--host` sends it: a system in `store`, and a record of its build.
    fn archive() -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        fake_wrath(&dir.path().join("store").join(SYSTEM), 0);
        fs::create_dir_all(dir.path().join("builds")).unwrap();
        fs::write(dir.path().join("builds/a-record"), "built").unwrap();
        let mut archive = tar::Builder::new(Vec::new());
        archive
            .append_dir_all("store", dir.path().join("store"))
            .unwrap();
        archive
            .append_dir_all("builds", dir.path().join("builds"))
            .unwrap();
        archive.into_inner().unwrap()
    }

    #[test]
    fn what_the_machine_lacks_is_sent_into_its_store_and_then_switched_to_with_its_own_wrath() {
        let root = machine();
        let mut client = connect(root.path(), Front::Root, None);
        let running = "0".repeat(40) + "-running";
        let (said, _) = call(
            &mut client,
            json!({ "verb": "have", "paths": [running, SYSTEM] }),
        );
        assert_eq!(said, [Said::Data(json!({ "missing": [SYSTEM] }))]);

        let ended = client.send(&mut archive().as_slice()).unwrap();
        assert_eq!(
            ended,
            Ended {
                exit: 0,
                error: None
            }
        );
        assert!(root.path().join("wrath/work/builds/a-record").is_file());
        let (said, _) = call(&mut client, json!({ "verb": "have", "paths": [SYSTEM] }));
        assert_eq!(said, [Said::Data(json!({ "missing": [] }))]);
        let leftovers: Vec<_> = fs::read_dir(root.path().join("wrath"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 2, "{leftovers:?}");

        let wrath = root
            .path()
            .join("wrath/store")
            .join(SYSTEM)
            .join("bin/wrath");
        let (said, ended) = call(
            &mut client,
            json!({ "verb": "apply", "system": SYSTEM, "how": "try", "seconds": 60 }),
        );
        assert!(said.contains(&Said::Out(format!(
            "{} try --yes --for 60s /wrath/store/{SYSTEM}",
            wrath.display()
        ))));
        assert_eq!(ended.exit, 0);
    }

    #[test]
    fn only_a_system_in_the_store_is_switched_to() {
        let root = machine();
        let mut client = connect(root.path(), Front::Root, None);
        let missing = format!("{SYSTEM} isn't a system in the store here; send it first");
        for (system, error) in [
            ("../../bin", "`apply` names a system in the store"),
            (SYSTEM, missing.as_str()),
        ] {
            let (_, ended) = call(&mut client, json!({ "verb": "apply", "system": system }));
            assert_eq!(ended.error.as_deref(), Some(error));
        }
    }

    #[test]
    fn logs_take_only_a_units_name() {
        let root = machine();
        let agent = Agent {
            root: root.path().to_owned(),
            caller: Caller::default(),
            rules: Vec::new(),
        };
        let command = agent
            .logs(&json!({ "unit": "sshd.service", "boot": -1 }))
            .unwrap();
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--no-pager",
                "--output=short-iso",
                "--unit=sshd.service",
                "--boot=-1",
                "--lines=200"
            ]
        );
        let followed = agent.logs(&json!({ "follow": true })).unwrap();
        assert_eq!(followed.get_args().last().unwrap(), "--follow");
        assert!(
            agent
                .logs(&json!({ "unit": "--file=/etc/shadow" }))
                .is_err()
        );
        assert!(agent.logs(&json!({ "unit": "a b" })).is_err());
    }

    #[test]
    fn what_never_ends_by_itself_is_stopped_once_the_caller_is_gone() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let out = Out::new(theirs);
        drop(ours);
        let mut endless = Command::new("sh");
        endless.args(["-c", "while :; do echo more; sleep 0.05; done"]);
        let started = std::time::Instant::now();
        assert_ne!(out.run_while_heard(&mut endless), 0);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn what_the_agent_runs_says_who_asked_for_it() {
        let root = machine();
        let agent = Agent {
            root: root.path().to_owned(),
            caller: Caller::from_identity(&laptop(&[], &[]).unwrap().to_string()).unwrap(),
            rules: Vec::new(),
        };
        let command = agent.wrath();
        let envs: Vec<_> = command.get_envs().collect();
        assert_eq!(
            envs,
            [(
                std::ffi::OsStr::new(crate::switching::CALLER),
                Some(std::ffi::OsStr::new("laptop (mr9k)"))
            )]
        );
    }
}
