//! `wrath agent`: the machine's wrath answering requests on a stream, its standard input and
//! output, for whatever opened it: `ssh NAME sudo wrath agent`, or a starmole service socket.
//!
//! The protocol, `wrath/agent/1`, is JSON lines. The caller sends a request, `{"verb": ...}` with
//! the verb's fields, and reads back lines of output, `{"out": ...}` and `{"err": ...}`, and data,
//! `{"data": ...}`, until `{"exit": N}`, with an `error` when the agent itself refused or failed.
//! While what it runs is quiet it says `{"alive": true}` now and then, which callers skip.
//! Requests follow one another until the caller closes the stream. `send` is followed by the
//! archive in chunks, each a line with its length and then that many bytes, and a `0` line last.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wrath_build::store::{STORE_DIR, StorePath, is_entry};
use wrath_build::whole;

use crate::activate::Unfinished;

mod block;
pub mod operation;
mod reads;

pub const PROTOCOL: &str = "wrath/agent/1";
/// The version of starmole's identity line this wrath reads.
const IDENTITY_VERSION: u64 = 1;
/// The longest request line the agent reads: room for a home's files as text, and no more, so
/// a caller can't run it out of memory.
const REQUEST_MAX: u64 = 64 << 20;
/// The longest identity line starmole sends, or chunk header `send` reads.
const LINE_MAX: u64 = 64 << 10;
/// How much a person may have in trees they stored that are still kept, so the store's disk
/// can't be filled through the agent.
const STORED_MAX: u64 = 1_000_000_000;

/// Where the configuration says who may do what through the agent, `[agent] allow`.
const ALLOW_FILE: &str = "etc/wrath/agent.json";

/// The verbs that only read.
const READING: &[&str] = &[
    "facts",
    "attest",
    "status",
    "plan",
    "logs",
    "dmesg",
    "units",
    "bundle",
    "get",
    "operation",
];
/// The verbs that change the machine.
const CHANGING: &[&str] = &[
    "have", "send", "apply", "keep", "rollback", "follow", "reboot", "provide", "store", "command",
    "install", "reset",
];
/// The verbs that run whatever system the caller chooses, and follow what they started. The
/// grant `push` gives them together, since whoever may do one of them is the machine's admin.
const PUSHING: &[&str] = &["have", "send", "apply", "keep", "rollback", "operation"];
/// What the agent says once it took a reset request, before the machine reboots into base and
/// the stream ends.
pub const RESET_TAKEN: &str = "taken";
/// The verbs the grant `install` gives besides itself: a live machine is sent what it installs.
const INSTALLING: &[&str] = &["have", "send"];

/// What a rule names to allow `verb`. `attest` proves the TPM whose endorsement key `facts`
/// shows, so whoever may read the one may ask for the other.
fn grant(verb: &str) -> &str {
    if PUSHING.contains(&verb) {
        "push"
    } else if verb == "attest" {
        "facts"
    } else {
        verb
    }
}

/// How often the agent says it's there while what it runs is quiet, well within what a caller
/// takes for a lost stream.
const ALIVE_EVERY: Duration = Duration::from_secs(3);

/// How often following an operation looks at its record.
const OPERATION_POLL: Duration = Duration::from_millis(100);

/// How many looks in a row find an operation that says it runs without a unit before it's taken
/// for one that ended with the machine going down.
const UNIT_POLLS: u32 = 30;

/// The build records that come with sent store paths, kept beside the store.
const RECORDS: &[&str] = &[
    "fixed",
    "refs",
    "listings",
    "actions",
    "e2e/objects",
    "builds",
];

/// What opened the stream, and so who's calling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Front {
    /// Root on the machine, as `sudo wrath agent` over SSH is: everything is allowed.
    Root,
    /// A starmole service with `identity = true`: its first line says which machine calls.
    Starmole,
    /// The socket people on the machine reach: the kernel says which user calls.
    Local,
    /// A starmole service for the console: its first line says which machine looks, then
    /// pages are asked for over HTTP, read-only.
    Block,
}

/// What opened the stream, with what it says of who calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    Root,
    Starmole,
    /// A local user, by the uid the kernel gave for the other end of the socket.
    Local(u32),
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
    /// The uid of a local user, whose name and groups come from the machine's user database.
    uid: Option<u32>,
}

impl Caller {
    /// The local user with `uid`, named and grouped by the machine at `root`'s `/etc/passwd` and
    /// `/etc/group`, or by number when they don't have it.
    fn local(root: &Path, uid: u32) -> Self {
        let passwd = fs::read_to_string(root.join("etc/passwd")).unwrap_or_default();
        let account = passwd.lines().find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            (fields.len() >= 4 && fields[2].parse() == Ok(uid))
                .then(|| (fields[0].to_owned(), fields[3].to_owned()))
        });
        let Some((name, gid)) = account else {
            return Self {
                name: uid.to_string(),
                uid: Some(uid),
                ..Self::default()
            };
        };
        let group = fs::read_to_string(root.join("etc/group")).unwrap_or_default();
        let groups = group
            .lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split(':').collect();
                let [group, _, id, members] = fields[..] else {
                    return None;
                };
                (id == gid || members.split(',').any(|member| member == name))
                    .then(|| group.to_owned())
            })
            .collect();
        Self {
            name,
            groups,
            uid: Some(uid),
            ..Self::default()
        }
    }

    /// starmole's identity line: the calling machine's certificate. Fields this wrath doesn't know
    /// are left alone, since starmole adds them freely; its `v` goes up only for a change a reader
    /// must notice, so one this wrath doesn't know is refused. starmole before 0.2 sends none.
    fn from_identity(line: &str) -> Result<Self, String> {
        // What starmole sent, cut short, for errors.
        let shown = if line.chars().count() > 200 {
            format!("{}…", line.chars().take(200).collect::<String>())
        } else {
            line.to_owned()
        };
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("the identity line isn't JSON ({e}): {shown}"))?;
        match &value["v"] {
            Value::Null => {}
            v if v.as_u64() == Some(IDENTITY_VERSION) => {}
            v => {
                return Err(format!(
                    "the identity line is version {v}, and this wrath reads version \
                     {IDENTITY_VERSION}: {shown}"
                ));
            }
        }
        let text = |key: &str| value[key].as_str().map(str::to_owned);
        Ok(Self {
            root: false,
            node: text("node")
                .ok_or_else(|| format!("the identity line names no `node`: {shown}"))?,
            name: text("name").unwrap_or_default(),
            tags: strings(&value["tags"]),
            user: text("user"),
            groups: strings(&value["groups"]),
            uid: None,
        })
    }

    /// Whether `from`, as a rule says it, is this caller: a calling machine by `tag:admin`,
    /// `group:ops`, `user:NAME`, `name:NAME` or `node:ID`, and a local user by `local:NAME` or
    /// `local-group:NAME`. Neither is ever taken for the other.
    fn is(&self, from: &str) -> bool {
        let Some((kind, value)) = from.split_once(':') else {
            return false;
        };
        match (self.uid, kind) {
            (Some(_), "local") => self.name == value,
            (Some(_), "local-group") | (None, "group") => self.groups.iter().any(|g| g == value),
            (None, "tag") => self.tags.iter().any(|t| t == value),
            (None, "user") => self.user.as_deref() == Some(value),
            (None, "name") => !self.name.is_empty() && self.name == value,
            (None, "node") => self.node == value,
            _ => false,
        }
    }

    /// The rule that would name this caller.
    fn rule_name(&self) -> String {
        match self.uid {
            Some(_) => format!("local:{}", self.name),
            None if self.name.is_empty() => format!("node:{}", self.node),
            None => format!("name:{}", self.name),
        }
    }

    /// Every `from` that [`Caller::is`] takes for this caller, as JSON.
    fn names(&self) -> String {
        if self.root {
            return json!(["root"]).to_string();
        }
        let each = |kind: &str, names: &[String]| -> Vec<String> {
            names.iter().map(|name| format!("{kind}:{name}")).collect()
        };
        let mut names = vec![self.rule_name()];
        if self.uid.is_some() {
            names.extend(each("local-group", &self.groups));
        } else {
            let node = format!("node:{}", self.node);
            if names[0] != node {
                names.push(node);
            }
            names.extend(self.user.iter().map(|user| format!("user:{user}")));
            names.extend(each("group", &self.groups));
            names.extend(each("tag", &self.tags));
        }
        json!(names).to_string()
    }

    fn describe(&self) -> String {
        if self.root {
            return if self.name.is_empty() {
                "root".into()
            } else {
                self.name.clone()
            };
        }
        if self.uid.is_some() {
            return self.rule_name();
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

/// What `provide` may build for a caller, `[agent.provide] build`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Building {
    /// What no trusted cache has is built, in the sandbox.
    #[default]
    Yes,
    /// Only what a trusted cache has.
    Fetched,
    /// Only what the running system's grapes has, and only from a trusted cache.
    System,
}

/// The configuration's `[agent]`: who may do what, and what `provide` builds.
fn read_config(root: &Path) -> Result<(Vec<Rule>, Building), String> {
    let path = root.join(ALLOW_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let rules = value["allow"].as_array().into_iter().flatten();
    let rules = rules
        .map(|rule| Rule {
            from: rule["from"].as_str().unwrap_or_default().to_owned(),
            verbs: strings(&rule["verbs"]),
        })
        .collect();
    let building = match value["provide"]["build"].as_str() {
        None | Some("yes") => Building::Yes,
        Some("fetched") => Building::Fetched,
        Some("system") => Building::System,
        Some(other) => {
            return Err(format!(
                "{}: `provide.build` is `yes`, `fetched` or `system`, not `{other}`",
                path.display()
            ));
        }
    };
    Ok((rules, building))
}

/// The strings in a JSON array, skipping anything else; none when it isn't an array.
fn strings(value: &Value) -> Vec<String> {
    let items = value.as_array().into_iter().flatten();
    items
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// Where install operation `id` keeps what its request carries, under the machine's root.
fn install_dir(id: &str) -> String {
    format!("run/wrath/install-{id}")
}

/// Removes what install operation `id` was given, when it was one.
pub fn forget_install(root: &Path, id: &str) {
    let _ = fs::remove_dir_all(root.join(install_dir(id)));
}

/// The fields of an `install` request that are secret, or too big for its record.
const INSTALL_GIVEN: &[&str] = &["config", "keys", "passphrase", "join"];

/// `request` as its operation's record keeps it: an install's without what it was given.
fn without_secrets(request: &Value) -> Value {
    let mut recorded = request.clone();
    if request["verb"] == "install"
        && let Some(fields) = recorded.as_object_mut()
    {
        for field in INSTALL_GIVEN {
            fields.remove(*field);
        }
    }
    recorded
}

/// Writes what an `install` request carries into `dir`, which only root reads: the configuration
/// unpacked, each of the machine's keys install knows under its name, the disks' passphrase and
/// the invite.
fn write_install(dir: &Path, request: &Value) -> Result<(), String> {
    use base64::Engine;
    use std::os::unix::fs::DirBuilderExt;
    let decode = |field: &str, text: &str| {
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(|e| format!("`{field}` isn't base64: {e}"))
    };
    let shown = |path: &Path, e: io::Error| format!("{}: {e}", path.display());
    let parent = dir.parent().expect("under /run/wrath");
    fs::create_dir_all(parent).map_err(|e| shown(parent, e))?;
    let _ = fs::remove_dir_all(dir);
    for each in [dir.to_path_buf(), dir.join("keys"), dir.join("config")] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&each)
            .map_err(|e| shown(&each, e))?;
    }
    let config = request["config"]
        .as_str()
        .ok_or("`install` carries the configuration")?;
    let config = decode("config", config)?;
    tar::Archive::new(flate2::read::GzDecoder::new(config.as_slice()))
        .unpack(dir.join("config"))
        .map_err(|e| format!("unpacking the configuration: {e}"))?;
    let keys = request["keys"].as_object().into_iter().flatten();
    for (key, secret) in keys {
        if !crate::machine_keys::KEYS
            .iter()
            .any(|(known, _)| known == key)
        {
            return Err(format!("`{key}` isn't a key install places"));
        }
        let secret = decode(key, secret.as_str().unwrap_or_default())?;
        let file = dir.join("keys").join(key);
        whole::replace(&file, secret, 0o600).map_err(|e| shown(&file, e))?;
    }
    for field in ["passphrase", "join"] {
        if let Some(text) = request[field].as_str() {
            let file = dir.join(field);
            whole::replace(&file, text, 0o600).map_err(|e| shown(&file, e))?;
        }
    }
    Ok(())
}

/// The machine's wrath serving one stream.
struct Agent {
    /// `/`, or a directory standing in for it in tests.
    root: PathBuf,
    caller: Caller,
    rules: Vec<Rule>,
    building: Building,
}

/// Serves requests from `input` until it closes, answering on `output`. The machine is at
/// `root`, `/` but in tests.
pub fn serve(
    root: &Path,
    opened: Opened,
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
) -> Result<(), String> {
    let caller = match opened {
        // Over SSH, sudo says whose login it was.
        Opened::Root => Caller {
            root: true,
            name: std::env::var("SUDO_USER").unwrap_or_default(),
            ..Caller::default()
        },
        Opened::Starmole => {
            let mut line = String::new();
            read_line_capped(&mut input, &mut line, LINE_MAX)
                .map_err(|e| format!("reading who calls: {e}"))?;
            Caller::from_identity(line.trim_end())?
        }
        Opened::Local(uid) => Caller::local(root, uid),
    };
    let (rules, building) = if caller.root {
        Default::default()
    } else {
        read_config(root)?
    };
    let agent = Agent {
        root: root.to_owned(),
        caller,
        rules,
        building,
    };
    let mut out = Out::new(output);
    let mut line = String::new();
    loop {
        line.clear();
        match read_line_capped(&mut input, &mut line, REQUEST_MAX) {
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
        let named = match self.with_command_named(request) {
            Ok(named) => named,
            Err(error) => return (2, Some(error)),
        };
        let request = &named;
        // Each of the commands modules add is allowed by its own name.
        let asked = match verb {
            "command" => format!("command:{}", request["name"].as_str().unwrap_or_default()),
            "operation" => self.started_as(request),
            // Each kind of status is too.
            "get" if request["kind"].is_string() => {
                format!("get:{}", request["kind"].as_str().unwrap_or_default())
            }
            _ => verb.to_owned(),
        };
        if verb != "hello" {
            if !READING.contains(&verb) && !CHANGING.contains(&verb) {
                return (2, Some(format!("there's no verb `{verb}`")));
            }
            if !self.allows(&asked) {
                self.log(&asked, "refused");
                return (1, Some(self.refusal(&asked)));
            }
        }
        self.log(&asked, "");
        let answered = match verb {
            "hello" => {
                out.data(json!({
                    "protocol": PROTOCOL,
                    "format": crate::generations::JSON_FORMAT,
                    "verbs": self.allowed_verbs(),
                }));
                Ok(0)
            }
            "facts" => {
                out.data(self.facts());
                Ok(0)
            }
            "attest" => self.attest(request).map(|answer| {
                out.data(answer);
                0
            }),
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
            "apply" | "keep" | "rollback" | "follow" | "install" => {
                self.operate(verb, request, out)
            }
            "operation" => match request["id"].as_str().filter(|id| operation::is_id(id)) {
                Some(id) => {
                    let skip = request["skip"].as_u64().unwrap_or(0);
                    self.follow(id, usize::try_from(skip).unwrap_or(usize::MAX), out)
                }
                None => Err("`operation` names an operation's `id`".into()),
            },
            "plan" => self.catching_up().map(|plan| {
                out.data(plan);
                0
            }),
            "dmesg" => Ok(out.run(&mut self.dmesg(request))),
            "units" => self.units(request, out),
            "get" => {
                let mut kinds = self.kinds();
                if let Some(kind) = request["kind"].as_str() {
                    kinds.retain(|name, _| name == kind);
                }
                out.data(json!(kinds));
                Ok(0)
            }
            "bundle" => {
                out.data(self.bundle());
                Ok(0)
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
            "reset" => self.reset(request, out),
            "provide" => self.provide(request, out),
            "store" => self.store(request, out),
            "command" => match self.module_command(request) {
                Ok((_, true)) => self.operate(verb, request, out),
                Ok((mut command, false)) => Ok(out.run(&mut command)),
                Err(e) => Err(e),
            },
            _ => unreachable!("checked above"),
        };
        match answered {
            Ok(exit) => (exit, None),
            Err(error) => (1, Some(error)),
        }
    }

    fn allowed_verbs(&self) -> Vec<&'static str> {
        READING
            .iter()
            .chain(CHANGING)
            .copied()
            .filter(|verb| self.allows(verb))
            .collect()
    }

    fn allows(&self, verb: &str) -> bool {
        self.caller.root
            || self.rules.iter().any(|rule| {
                self.caller.is(&rule.from)
                    && rule.verbs.iter().any(|allowed| {
                        allowed == "*"
                            || allowed == grant(verb)
                            || (allowed == "install" && INSTALLING.contains(&verb))
                            // Whoever may start an operation may follow it again.
                            || (verb == "operation" && allowed == "follow")
                            // Whoever may run one command a module adds, or read one kind of
                            // status, is told there are some.
                            || (["command", "get"].contains(&verb)
                                && allowed.split_once(':').is_some_and(|(kind, _)| kind == verb))
                    })
            })
    }

    fn refusal(&self, verb: &str) -> String {
        let from = self.caller.rule_name();
        format!(
            "{} may not `{verb}` here; the machine's configuration allows it with \
             `[agent] allow = [{{ from = \"{from}\", verbs = [\"{}\"] }}]`",
            self.caller.describe(),
            grant(verb)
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

    /// The running system's wrath, or on a machine without a wrath system, the one `wrath setup`
    /// installed.
    fn wrath(&self) -> Command {
        let running = self.path("/run/system/bin/wrath");
        if running.exists() {
            return self.wrath_at(running);
        }
        self.wrath_at(self.path(crate::setup::WRATH))
    }

    /// The wrath at `program`, told who asked for what it does.
    fn wrath_at(&self, program: PathBuf) -> Command {
        let mut command = Command::new(program);
        command
            .env(crate::switching::CALLER, self.caller.describe())
            .env(crate::switching::CALLER_IS, self.caller.names());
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
    /// runs and what that was built from, an unfinished switch with the model it started from,
    /// and its hardware.
    fn facts(&self) -> Value {
        let running = fs::canonicalize(self.path("/run/system")).ok();
        let unfinished = Unfinished::of_running(&self.root);
        let from_model = unfinished
            .as_ref()
            .and_then(|unfinished| unfinished.from.as_deref())
            .and_then(|from| self.store_entry(from))
            .and_then(|entry| self.read(&format!("{STORE_DIR}/{entry}/etc/wrath/model.json")));
        json!({
            "format": crate::generations::JSON_FORMAT,
            "protocol": PROTOCOL,
            "machine": self.read(crate::machine::MACHINE_FILE),
            "name": self.name(),
            "node": self.node(),
            "sealed": crate::base::sealed(&self.path("/boot")),
            "running": running.map(|path| path.display().to_string()),
            "model": self.read(&format!("/run/system/{}", crate::switching::MODEL)),
            "built_from": self.read(&format!("/run/system/{}", wrath_build::graph::PACKAGE_KEYS)),
            "unfinished": unfinished.map(|unfinished| json!({
                "error": unfinished.error,
                "from_model": from_model,
            })),
            "hardware": wrath_inventory::read(&wrath_inventory::Machine::at(
                &self.root,
                Box::new(wrath_inventory::run_installed),
            )),
        })
    }

    /// The machine's name: the one it was installed with, or else its hostname.
    fn name(&self) -> Option<String> {
        let given = self.read(crate::machine::MACHINE_FILE).unwrap_or_default();
        let given = crate::machine::Given::parse(&given, crate::machine::MACHINE_FILE).ok()?;
        crate::machine::name(&given)
    }

    /// The machine's starmole node id, when it runs starmole.
    fn node(&self) -> Option<String> {
        let starmole = self.path("/run/system/bin/starmole");
        if !starmole.exists() {
            return None;
        }
        let out = Command::new(starmole).arg("id").output().ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|line| {
                let id = line.strip_prefix("node")?.trim();
                (!id.is_empty()).then(|| id.to_owned())
            })
    }

    /// Takes a signed request to reset or wipe the machine, checked against the keys its
    /// configuration lists in `agent.reset_signed_by`, puts it on the ESP with the invite base
    /// joins starmole with, and reboots into base once, which checks it again and acts on it.
    fn reset(&self, request: &Value, out: &Out) -> Result<i32, String> {
        let esp = self.path("/boot");
        if !esp.join(crate::base::ENTRY).is_file() {
            return Err(
                "this machine has no base to reset from; give its disks a partition with \
                 `base = true`"
                    .into(),
            );
        }
        let text = request["request"]
            .as_str()
            .ok_or("`reset` carries the signed `request`")?;
        let signature = request["signature"]
            .as_str()
            .ok_or("`reset` carries the request's `signature`")?;
        let model = self
            .read(&format!("/run/system/{}", crate::switching::MODEL))
            .and_then(|text| wrath_model::Model::from_json(&text).ok());
        let signed_by = model
            .as_ref()
            .map(crate::reset::signers)
            .unwrap_or_default();
        let name = self
            .name()
            .ok_or("this machine has no name to check the request against")?;
        let node = self.node();
        let hardware = wrath_inventory::read(&wrath_inventory::Machine::at(
            &self.root,
            Box::new(wrath_inventory::run_installed),
        ));
        let me = crate::reset::Me {
            name: &name,
            node: node.as_deref(),
            uuid: crate::machines::uuid(&hardware),
        };
        let now = crate::release::follow::now();
        let keys = crate::reset::keys(&signed_by)?;
        let (taken, kind) =
            crate::reset::verify(text.as_bytes(), signature, &keys, &me, Some(now))?;
        if let Some(system) = &taken.system {
            self.carry(system, out)?;
        }
        crate::base::put_request(&esp, text, signature, request["invite"].as_str())?;
        let said = format!("{RESET_TAKEN}; rebooting into base to {}", kind.as_str());
        out.send(json!({ "out": said }));
        Ok(out.run(self.systemd("systemctl").args([
            "reboot",
            "--no-block",
            &format!("--boot-loader-entry={}", crate::base::ENTRY_NAME),
        ])))
    }

    /// Copies `system`, which a reset request names for base to install, to base's partition. It
    /// has to be the system the machine runs, and one that signs in by its identity, since nobody
    /// is there to let it into starmole once base installed it.
    fn carry(&self, system: &str, out: &Out) -> Result<(), String> {
        let running = fs::canonicalize(self.path("/run/system"))
            .ok()
            .and_then(|path| self.store_entry(&path));
        if running.as_deref() != Some(system) {
            return Err(format!(
                "the request names the system {system} for base to install, and this machine runs \
                 {}",
                running.as_deref().unwrap_or("none")
            ));
        }
        if !crate::sign_in::signs_in(&self.path(STORE_DIR).join(system)) {
            return Err(
                "this machine doesn't sign in by its identity (`services.starmole.sign_in.node`), \
                 so once base installed it nothing would let it into starmole; reset it without \
                 `--install`"
                    .into(),
            );
        }
        out.send(json!({ "out": "copying the system it runs to base, which installs it" }));
        crate::base::carry(&self.root, &Path::new(STORE_DIR).join(system))
    }

    /// What proves the machine's TPM: with no `credential`, its endorsement key and the name of
    /// the attestation key a challenge is bound to; with one, the secret it holds, which only
    /// this TPM can open.
    fn attest(&self, request: &Value) -> Result<Value, String> {
        use base64::Engine;
        let tpm2 = self.path("/run/system/bin/tpm2");
        let device = self.path("/dev/tpmrm0");
        if device.exists() && !tpm2.exists() {
            return Err("this machine has a TPM, and no tpm2-tools to prove it with".into());
        }
        match request["credential"].as_str() {
            None => crate::attest::keys(&tpm2, &device),
            Some(text) => {
                let credential = base64::engine::general_purpose::STANDARD
                    .decode(text)
                    .map_err(|e| format!("the credential isn't base64: {e}"))?;
                crate::attest::activate(&tpm2, &credential)
            }
        }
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
        // A store path has no setuid programs and nothing others may change; wrappers give the
        // few that need it their bits on the machine.
        unpacking.set_mask(0o7022);
        unpacking.set_preserve_mtime(true);
        unpacking.set_overwrite(false);
        unpacking
            .unpack(staged.path())
            .map_err(|e| format!("unpacking what was sent: {e}"))?;
        check_addresses(staged.path())?;
        whole::on_disk(staged.path()).map_err(|e| format!("keeping what was sent: {e}"))?;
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
            "now" if request["no_guards"] == true => {
                command.args(["apply", "--yes", "--no-guards"])
            }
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

    /// Starts `verb`, a switch, as an operation and follows it to its end. When the request's
    /// `id` names one already started, it follows that one and starts nothing, so a caller that
    /// lost its connection can send the same request again.
    fn operate(&self, verb: &str, request: &Value, out: &Out) -> Result<i32, String> {
        let id = match request["id"].as_str() {
            Some(id) if operation::is_id(id) => id.to_owned(),
            Some(_) => {
                return Err("an operation's `id` is letters, digits and dashes, at most 64".into());
            }
            None => operation::new_id(),
        };
        if operation::read(&self.root, &id).is_none() {
            self.start(verb, &id, request, out)?;
        }
        self.follow(&id, 0, out)
    }

    /// Records operation `id` and starts it as a transient unit, which ends the record itself.
    fn start(&self, verb: &str, id: &str, request: &Value, out: &Out) -> Result<(), String> {
        let command = if verb == "apply" {
            self.apply(request)?
        } else if verb == "command" {
            self.module_command(request)?.0
        } else if verb == "install" {
            self.install(id, request)?
        } else if verb == "follow" {
            // What the upgrade timer runs: catching up with what the machine follows, as its own
            // configuration says, whoever asks.
            let mut command = self.wrath();
            command.args(["apply", "--automatic"]);
            command
        } else {
            // `keep` or `rollback`, to a generation when the request names one.
            let mut command = self.wrath();
            command.arg(verb);
            if let Some(number) = request["generation"]
                .as_u64()
                .filter(|_| verb == "rollback")
            {
                command.arg(number.to_string());
            }
            command
        };
        // A switch moves `/run/system`, so the unit names the wrath it runs, the one that ends
        // its record too, by its place in the store.
        let wrath = fs::canonicalize(command.get_program())
            .map_err(|e| format!("{}: {e}", command.get_program().to_string_lossy()))?;
        let caller = self.caller.describe();
        let recorded = without_secrets(request);
        operation::write(
            &self.root,
            &operation::started(id, verb, &caller, &recorded),
        )?;
        let mut run = self.systemd("systemd-run");
        run.args(["--quiet", "--collect", "--service-type=exec"])
            .arg(format!("--unit={}", operation::unit(id)))
            // What it builds waits for what the machine is for.
            .args(["--property=CPUWeight=20", "--property=IOWeight=20"])
            .arg(format!("--setenv={}={caller}", crate::switching::CALLER))
            .arg(format!(
                "--setenv={}={}",
                crate::switching::CALLER_IS,
                self.caller.names()
            ))
            .arg(format!(
                "--property=ExecStopPost={} agent --ended {id}",
                wrath.display()
            ))
            .arg("--")
            .arg(&wrath)
            .args(command.get_args());
        let (exit, _) = out.run_capturing(&mut run);
        if exit != 0 {
            // What never started isn't an operation: the same id may start it again.
            operation::forget(&self.root, id);
            forget_install(&self.root, id);
            return Err(format!("operation {id} didn't start"));
        }
        Ok(())
    }

    /// The command that installs a system sent to this live machine onto its disks with its own
    /// wrath. The configuration, the machine's keys, the disks' passphrase and the invite the
    /// request carries go in a directory only root reads, removed when the operation ends.
    fn install(&self, id: &str, request: &Value) -> Result<Command, String> {
        if self.path(crate::machine::MACHINE_FILE).exists() {
            return Err(
                "this machine is installed already; `install` is for one booted from a \
                        live system"
                    .into(),
            );
        }
        let name = request["system"]
            .as_str()
            .filter(|name| is_entry(name))
            .ok_or("`install` names a system in the store")?;
        let system = self.path(STORE_DIR).join(name);
        let wrath = system.join("bin/wrath");
        if !wrath.is_file() {
            return Err(format!(
                "{name} isn't a system in the store here; send it first"
            ));
        }
        let dir = self.path(&install_dir(id));
        if let Err(e) = write_install(&dir, request) {
            forget_install(&self.root, id);
            return Err(e);
        }
        let shown = format!("/{}", install_dir(id));
        let mut command = self.wrath_at(wrath);
        command
            .args(["install", "--yes", "--config"])
            .arg(format!("{shown}/config"))
            .arg(format!("--built={STORE_DIR}/{name}"))
            .arg(format!("--keys={shown}/keys"));
        let text = |field: &str| request[field].as_str();
        // Each as `--flag=VALUE`, so no value is taken for a flag.
        for flag in ["name", "role", "hardware"] {
            if let Some(value) = text(flag) {
                command.arg(format!("--{flag}={value}"));
            }
        }
        for disk in strings(&request["disks"]) {
            command.arg(format!("--disk={disk}"));
        }
        if text("passphrase").is_some() {
            command.arg(format!("--passphrase-file={shown}/passphrase"));
        }
        if text("join").is_some() {
            command.arg(format!("--join={shown}/join"));
        }
        for flag in ["wipe", "test"] {
            if request[flag] == true {
                command.arg(format!("--{flag}"));
            }
        }
        Ok(command)
    }

    /// `request` with the command its `words` start with as its `name`, and the words after it as
    /// its `args`: a caller that hasn't seen which commands the machine has can't tell where the
    /// name ends. Words no command starts with are all its name, which is then refused or not found
    /// like any other.
    fn with_command_named(&self, request: &Value) -> Result<Value, String> {
        let mut request = request.clone();
        if request["verb"] == "command" && request["words"].is_array() {
            let words = strings(&request["words"]);
            let listed = self.commands()?;
            match crate::commands::find(&listed, &words) {
                Some((name, _, args)) => {
                    request["name"] = json!(name);
                    request["args"] = json!(args);
                }
                None => request["name"] = json!(words.join(" ")),
            }
        }
        Ok(request)
    }

    /// What following the operation `request` names takes: being allowed what it does.
    fn started_as(&self, request: &Value) -> String {
        let id = request["id"].as_str().filter(|id| operation::is_id(id));
        let record = id.and_then(|id| operation::read(&self.root, id));
        let record = record.unwrap_or_default();
        match (record["verb"].as_str(), record["name"].as_str()) {
            (Some("command"), Some(name)) => format!("command:{name}"),
            (Some(verb), _) => verb.to_owned(),
            (None, _) => "operation".to_owned(),
        }
    }

    /// The commands the running system's modules add.
    fn commands(&self) -> Result<BTreeMap<String, crate::commands::Listed>, String> {
        let system = self.path("/run/system");
        let system = fs::canonicalize(&system).map_err(|e| format!("{}: {e}", system.display()))?;
        crate::commands::listed(&system)
    }

    /// The command line that runs the command a module adds that `request` names, with its `args`,
    /// which never go through a shell, and whether the module says it runs as an operation.
    fn module_command(&self, request: &Value) -> Result<(Command, bool), String> {
        let name = request["name"]
            .as_str()
            .ok_or("`command` takes a command's `name`")?;
        let listed = self.commands()?;
        let listed = listed
            .get(name)
            .ok_or_else(|| format!("there's no command `{name}` here"))?;
        let args: Vec<&str> = match &request["args"] {
            Value::Null => Vec::new(),
            Value::Array(args) => args
                .iter()
                .map(|arg| arg.as_str().ok_or("a command's `args` are strings"))
                .collect::<Result<_, _>>()?,
            _ => return Err("a command's `args` are a list of strings".into()),
        };
        let mut command = self.wrath();
        command.args(name.split(' ')).args(args);
        Ok((command, listed.operation))
    }

    /// Passes on what operation `id` prints, past its first `skip` lines, until it ends or the
    /// caller goes, and then its record. Its exit status is the operation's.
    fn follow(&self, id: &str, skip: usize, out: &Out) -> Result<i32, String> {
        if operation::read(&self.root, id).is_none() {
            return Err(format!("there's no operation {id}"));
        }
        // What the operation's own programs print, without systemd's lines about its unit, which
        // repeat the whole command it runs.
        let mut journal = self.systemd("journalctl");
        journal
            .args(["--follow", "--output=cat", "--lines=all"])
            .arg(format!("_SYSTEMD_UNIT={}", operation::unit(id)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = journal
            .spawn()
            .map_err(|e| format!("cannot run journalctl: {e}"))?;
        let lines = out.lines.clone();
        let printed = child.stdout.take().expect("piped");
        let passing = std::thread::spawn(move || {
            for line in BufReader::new(printed)
                .lines()
                .map_while(Result::ok)
                .skip(skip)
            {
                let _ = lines.send(json!({ "out": line }));
            }
        });
        let mut polls = 0_u32;
        let mut without_unit = 0;
        let record = loop {
            // A line now and then says the stream is alive while the operation is quiet.
            polls += 1;
            if polls.is_multiple_of(30) {
                out.send(json!({ "alive": true }));
            }
            match operation::read(&self.root, id) {
                Some(record) if operation::running(&record) && !out.is_gone() => {
                    without_unit = if operation::has_unit(&self.root, id) {
                        0
                    } else {
                        without_unit + 1
                    };
                    // Longer than starting a unit takes: there won't be one.
                    if without_unit > UNIT_POLLS {
                        break json!({ "state": "cut off" });
                    }
                }
                Some(record) => break record,
                None => break json!({ "id": id, "state": "unknown" }),
            }
            std::thread::sleep(OPERATION_POLL);
        };
        // What the unit printed last can reach the journal after it ended.
        std::thread::sleep(OPERATION_POLL * 4);
        let _ = child.kill();
        let _ = child.wait();
        let _ = passing.join();
        if record["state"] == "cut off" {
            return Err(format!(
                "operation {id} was cut off: the machine went down while it ran"
            ));
        }
        let exit = record["exit"]
            .as_i64()
            .and_then(|exit| i32::try_from(exit).ok());
        out.data(record);
        Ok(exit.unwrap_or(1))
    }

    /// Fetches or builds the packages a request names with the running system's wrath, for the
    /// caller, and says where each is. One request per caller runs at a time.
    fn provide(&self, request: &Value, out: &Out) -> Result<i32, String> {
        let packages = strings(&request["packages"]);
        if packages.is_empty() {
            return Err("`provide` lists `packages`".into());
        }
        if let Some(why) = packages
            .iter()
            .find_map(|reference| refused(reference, self.building))
        {
            return Err(why);
        }
        let uid = self.caller.uid.unwrap_or(0);
        let mut command = self.wrath();
        command.args(["provide", "--uid", &uid.to_string()]);
        if let Some(link) = keep_link(request)? {
            command.args(["--keep", link]);
        }
        if self.building != Building::Yes {
            command.arg("--fetch-only");
        }
        command.arg("--").args(&packages);
        let _turn = self.turn(uid)?;
        let (exit, printed) = out.run_capturing(&mut command);
        if exit == 0 {
            let paths: Value = serde_json::from_str(printed.trim())
                .map_err(|e| format!("the running wrath said where they are oddly: {e}"))?;
            out.data(paths);
        }
        Ok(exit)
    }

    /// Puts a tree the caller worked out, such as a home's files, into the store, and says where.
    /// It's kept for the caller while `keep`, a link of theirs, points at it, and for as long as
    /// `clean` keeps what people asked for lately.
    fn store(&self, request: &Value, out: &Out) -> Result<i32, String> {
        let uid = self
            .caller
            .uid
            .ok_or("`store` is for people on this machine, who it keeps the tree for")?;
        let kind = request["kind"]
            .as_str()
            .ok_or("`store` says the `kind` of tree")?;
        let objects = request["objects"]
            .as_object()
            .ok_or("`store` gives the `objects` its files hold")?;
        let keep = keep_link(request)?.map(Path::new);
        let _turn = self.turn(uid)?;
        let stored = crate::roots::stored_trees(&self.root, uid)
            .iter()
            .map(|tree| wrath_build::collect::size(&self.path(&tree.inside())))
            .sum();
        within_budget(stored, STORED_MAX)?;
        let work = self.path("/wrath/work");
        let path = wrath_build::graph::store_tree(&work, kind, &request["entries"], objects)?;
        crate::roots::record(
            &self.root,
            uid,
            path.hash(),
            std::slice::from_ref(&path),
            keep,
        )?;
        out.data(json!({ "path": path.inside() }));
        Ok(0)
    }

    /// Waits for `uid`'s turn to have packages provided or trees stored.
    fn turn(&self, uid: u32) -> Result<fs::File, String> {
        let dir = crate::roots::user_dir(&self.root, uid)?;
        crate::roots::lock_file(&dir.join("lock"))
    }

    /// The journal, for a unit or a boot.
    fn logs(&self, request: &Value) -> Result<Command, String> {
        let mut command = self.systemd("journalctl");
        command.args(["--no-pager", "--output=short-iso"]);
        if let Some(unit) = request["unit"].as_str() {
            command.arg(format!("--unit={}", unit_name(unit)?));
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

/// Refuses storing more for someone who has `stored` bytes in trees already, over `max`.
fn within_budget(stored: u64, max: u64) -> Result<(), String> {
    if stored <= max {
        return Ok(());
    }
    Err(format!(
        "you have {} in trees stored here, and the most is {}; trees no link of yours keeps go \
         once the machine cleans what's gone unused",
        wrath_build::progress::size(stored),
        wrath_build::progress::size(max),
    ))
}

/// Reads a line into `line` like [`BufRead::read_line`], refusing one longer than `max` bytes.
fn read_line_capped(input: &mut impl BufRead, line: &mut String, max: u64) -> io::Result<usize> {
    let read = input.by_ref().take(max + 1).read_line(line)?;
    if read as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a line longer than {max} bytes"),
        ));
    }
    Ok(read)
}

/// `unit` when it's a unit's name, which nothing on a command line can take for anything else.
fn unit_name(unit: &str) -> Result<&str, String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "@._-:\\".contains(c);
    if unit.is_empty() || unit.starts_with('-') || !unit.chars().all(allowed) {
        return Err(format!("`{unit}` isn't a unit's name"));
    }
    Ok(unit)
}

/// Why the agent won't take `reference`, when it won't: it takes a package as a set names it,
/// `jq`, from grapes (`wrath#jq`, `grapes#jq`), a source the running system declares
/// (`acme#jq`), or a repository on the web (`github:owner/repo/REF#jq`, `https://…#jq`), and
/// with `building` at `system`, only from grapes. Nothing in it can be taken for anything else on
/// a command line, and nothing names a directory on the machine.
fn refused(reference: &str, building: Building) -> Option<String> {
    let (source, name) = reference.split_once('#').unwrap_or(("wrath", reference));
    let plain = |text: &str, also: &str| {
        text.starts_with(|c: char| c.is_ascii_alphanumeric())
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || also.contains(c))
    };
    if name.len() > 128 || !plain(name, "._+-") {
        return Some(format!(
            "`{reference}`: a package is named as its set names it, such as `jq`"
        ));
    }
    let from_grapes = matches!(source, "wrath" | "grapes");
    if building == Building::System && !from_grapes {
        return Some(format!(
            "`{reference}`: this machine's agent provides only packages its running system's \
             grapes has"
        ));
    }
    let on_the_web = ["github:", "https://"]
        .iter()
        .any(|scheme| source.starts_with(scheme))
        && source.len() <= 512
        && plain(source, "._~/:%?=&+@-")
        && !source.split('/').any(|part| part == "..");
    if from_grapes || on_the_web || (source.len() <= 64 && plain(source, "_-")) {
        return None;
    }
    Some(format!(
        "`{reference}`: the agent fetches sets from `github:` and `https://`, or a source the \
         machine's configuration declares"
    ))
}

/// Refuses what was sent, unpacked at `staged`, when a store path in it doesn't hold what its
/// name says: a build record names its outputs, which are named by their contents.
fn check_addresses(staged: &Path) -> Result<(), String> {
    let Ok(records) = fs::read_dir(staged.join("fixed")) else {
        return Ok(());
    };
    let lab = wrath_build::store::Lab::new(staged);
    for record in records {
        let record = record.map_err(|e| format!("what was sent: {e}"))?.path();
        let text = fs::read_to_string(&record).map_err(|e| format!("what was sent: {e}"))?;
        for (_, name) in text
            .split_whitespace()
            .filter_map(|output| output.split_once('='))
        {
            if !is_entry(name) {
                return Err(format!(
                    "what was sent records `{name}`, which isn't a store path"
                ));
            }
            let path = StorePath::from_hash(name);
            if lab.on_host(&path).exists() && wrath_build::content::address(&lab, &path)? != path {
                return Err(format!(
                    "what was sent as {name} doesn't hold what its name says, so none of it \
                     was taken"
                ));
            }
        }
    }
    Ok(())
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
            whole::draft::rename(entry.path(), &target)
                .map_err(|e| format!("{}: {e}", target.display()))?;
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
            read_line_capped(&mut self.input, &mut line, LINE_MAX)?;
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

    /// Whether writing to the caller failed, so it's gone.
    fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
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

    /// Runs `command`, passing on what it prints on stderr as it prints it, and returns its exit
    /// status with what it printed on stdout.
    fn run_capturing(&self, command: &mut Command) -> (i32, String) {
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
                return (127, String::new());
            }
        };
        let lines = self.lines.clone();
        let stderr = child.stderr.take().expect("piped");
        let passing = std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = lines.send(json!({ "err": line }));
            }
        });
        let mut printed = String::new();
        let _ = child
            .stdout
            .take()
            .expect("piped")
            .read_to_string(&mut printed);
        let _ = passing.join();
        let exit = child.wait().map_or(1, |status| status.code().unwrap_or(1));
        (exit, printed)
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
        let mut heard = Instant::now();
        while matches!(child.try_wait(), Ok(None)) {
            if while_heard && self.is_gone() {
                let _ = child.kill();
                break;
            }
            if heard.elapsed() > ALIVE_EVERY {
                self.send(json!({ "alive": true }));
                heard = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(20));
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
pub enum Said {
    Out(String),
    Err(String),
    Data(Value),
}

/// How a request ended.
#[derive(Debug, PartialEq)]
pub struct Ended {
    pub exit: i32,
    pub error: Option<String>,
}

/// The calling end: requests to an agent over a stream, as `--host` sends them.
pub struct Client<R, W> {
    input: R,
    output: W,
    /// When a line last came from the agent.
    heard: Arc<Mutex<Instant>>,
    /// How many more bytes it reads, for a caller that asks a machine it doesn't trust.
    pub most: u64,
}

impl<R: BufRead, W: Write> Client<R, W> {
    pub fn new(input: R, output: W) -> Self {
        Self {
            input,
            output,
            heard: Arc::new(Mutex::new(Instant::now())),
            most: u64::MAX,
        }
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

    /// When a line last came from the agent, which a watcher reads while a call waits.
    pub fn heard(&self) -> Arc<Mutex<Instant>> {
        Arc::clone(&self.heard)
    }

    fn request(&mut self, request: &Value) -> Result<(), String> {
        writeln!(self.output, "{request}").map_err(gone)
    }

    fn replies(&mut self, mut each: impl FnMut(Said)) -> Result<Ended, String> {
        let mut line = String::new();
        loop {
            line.clear();
            let mut input = self.input.by_ref().take(self.most);
            let read = input.read_line(&mut line).map_err(gone)?;
            self.most = input.limit();
            if self.most == 0 {
                return Err("the agent said too much".into());
            }
            if read == 0 {
                return Err("the agent closed the connection".into());
            }
            if let Ok(mut heard) = self.heard.lock() {
                *heard = Instant::now();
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

fn gone(e: io::Error) -> String {
    format!("the connection to the agent: {e}")
}

/// `wrath agent`: serves its standard input and output.
pub fn run(front: Front) -> Result<std::process::ExitCode, String> {
    if !rustix::process::geteuid().is_root() {
        return Err("the agent runs as root".into());
    }
    let opened = match front {
        Front::Block => {
            block::serve(Path::new("/"), BufReader::new(io::stdin()), io::stdout())?;
            return Ok(std::process::ExitCode::SUCCESS);
        }
        Front::Root => Opened::Root,
        Front::Starmole => Opened::Starmole,
        // The kernel's word for who's at the other end, never anything the caller sends.
        Front::Local => {
            let peer = rustix::net::sockopt::socket_peercred(io::stdin())
                .map_err(|e| format!("the local front is a unix socket on standard input: {e}"))?;
            Opened::Local(peer.uid.as_raw())
        }
    };
    let input = BufReader::new(io::stdin());
    serve(Path::new("/"), opened, input, io::stdout())?;
    Ok(std::process::ExitCode::SUCCESS)
}

/// Has the machine's agent at `socket` fetch or build `packages` for this user, passing on what
/// it says as it goes, and returns where each is in the store, in the same order.
pub fn provide_through(
    socket: &Path,
    packages: &[String],
    keep: Option<&Path>,
) -> Result<Vec<StorePath>, String> {
    let request = json!({ "verb": "provide", "packages": packages, "keep": keep });
    let paths = ask(socket, &request, "provide packages").map_err(|e| {
        e.unwrap_or_else(|| format!("the agent couldn't provide {}", packages.join(", ")))
    })?;
    packages
        .iter()
        .map(|name| {
            in_store(&paths[name]).ok_or_else(|| format!("the agent didn't say where `{name}` is"))
        })
        .collect()
}

/// Has the machine's agent at `socket` put a tree this user worked out into the store, as
/// [`wrath_build::graph::store_tree`] takes it, kept while `keep` points at it, and returns where
/// it is.
pub fn store_through(
    socket: &Path,
    kind: &str,
    entries: &Value,
    objects: &serde_json::Map<String, Value>,
    keep: Option<&Path>,
) -> Result<StorePath, String> {
    let request = json!({
        "verb": "store", "kind": kind, "entries": entries, "objects": objects, "keep": keep,
    });
    let stored = ask(socket, &request, "store what you've made")
        .map_err(|e| e.unwrap_or_else(|| "the agent couldn't store it".to_owned()))?;
    in_store(&stored["path"]).ok_or_else(|| "the agent didn't say where it stored it".to_owned())
}

/// Sends `request` to the agent at `socket`, passing on what it says as it goes, and returns its
/// data. An error is the agent's, or none when it only failed, for the caller to say what failed.
fn ask(socket: &Path, request: &Value, to: &str) -> Result<Value, Option<String>> {
    let stream = std::os::unix::net::UnixStream::connect(socket).map_err(|e| {
        format!(
            "only root writes this machine's store, and there's no agent at {} to {to} ({e}); \
             the configuration turns it on with the `agent` module",
            socket.display()
        )
    })?;
    let reading = stream.try_clone().map_err(gone)?;
    let mut client = Client::new(BufReader::new(reading), stream);
    let mut data = Value::Null;
    let ended = client.call(request, |said| match said {
        Said::Out(line) | Said::Err(line) => eprintln!("{line}"),
        Said::Data(said) => data = said,
    })?;
    if let Some(error) = ended.error {
        if error.starts_with("there's no verb") {
            return Err(Some(format!(
                "the machine's agent is older than this wrath and can't {to}; the running \
                 system's wrath, /run/system/bin/wrath, matches it ({error})"
            )));
        }
        return Err(Some(error));
    }
    if ended.exit != 0 {
        return Err(None);
    }
    Ok(data)
}

/// The link a request names for keeping what it gets, when it names one.
fn keep_link(request: &Value) -> Result<Option<&str>, &'static str> {
    request
        .get("keep")
        .filter(|keep| !keep.is_null())
        .map(|link| {
            link.as_str()
                .filter(|link| link.starts_with('/'))
                .ok_or("`keep` is an absolute path")
        })
        .transpose()
}

/// The store path `value` names as the machine has it, `/wrath/store/<entry>`.
fn in_store(value: &Value) -> Option<StorePath> {
    value
        .as_str()
        .and_then(|path| path.strip_prefix(&format!("{STORE_DIR}/")))
        .filter(|hash| is_entry(hash))
        .map(StorePath::from_hash)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;

    const SYSTEM: &str = "0123456789abcdef0123456789abcdef01234567-system";

    /// A machine at a temporary root whose running wrath prints its arguments and a line on
    /// stderr, and exits with 3.
    pub(super) fn machine() -> tempfile::TempDir {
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
        fake_systemd(root.path(), &system);
        root
    }

    /// `systemd-run` that writes down how it was run in `systemd-run.log`, runs what follows
    /// `--` at once with what it prints kept as the journal would, and ends the operation's
    /// record as its `ExecStopPost` would; and `journalctl` that prints what was kept.
    pub(crate) fn fake_systemd(root: &Path, system: &Path) {
        let bin = system.join("systemd/bin");
        fs::create_dir_all(&bin).unwrap();
        let root = root.display();
        let run = format!(
            "#!/bin/sh\necho \"$*\" >> {root}/systemd-run.log\n\
             for arg; do case $arg in --unit=*) unit=${{arg#--unit=}};; esac; done\n\
             while [ \"$1\" != -- ]; do shift; done; shift\n\
             \"$@\" > {root}/journal-$unit 2>&1; status=$?\n\
             id=${{unit#wrath-op-}}; id=${{id%.service}}\n\
             if [ $status = 0 ]; then state=succeeded; else state=failed; fi\n\
             sed -i \"s/\\\"state\\\":\\\"running\\\"/\\\"state\\\":\\\"$state\\\",\\\"exit\\\":$status/\" \
             {root}/wrath/operations/$id.json\n"
        );
        let journal = format!(
            "#!/bin/sh\nfor arg; do unit=${{arg#_SYSTEMD_UNIT=}}; done\ncat {root}/journal-$unit\n"
        );
        let systemctl = "#!/bin/sh\ncase $1 in\n\
            list-units) echo '[{\"unit\":\"broken.service\",\"active\":\"failed\"}]';;\n\
            status) echo \"status of $*\"; exit 3;;\nesac\n"
            .to_owned();
        for (name, script) in [
            ("systemd-run", run),
            ("journalctl", journal),
            ("systemctl", systemctl),
        ] {
            crate::fake_program(&bin.join(name), &script);
        }
    }

    fn fake_wrath(system: &Path, exit: i32) {
        let bin = system.join("bin");
        fs::create_dir_all(&bin).unwrap();
        crate::fake_program(
            &bin.join("wrath"),
            &format!("#!/bin/sh\necho \"$0 $*\"\necho said on stderr >&2\nexit {exit}\n"),
        );
    }

    type Connected = Client<BufReader<UnixStream>, UnixStream>;

    /// A client connected to an agent serving the machine at `root`, sent `identity` first when
    /// there is one.
    fn connect(root: &Path, opened: Opened, identity: Option<Value>) -> Connected {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let root = root.to_owned();
        let output = theirs.try_clone().unwrap();
        std::thread::spawn(move || serve(&root, opened, BufReader::new(theirs), output));
        let mut writer = ours.try_clone().unwrap();
        if let Some(identity) = identity {
            writeln!(writer, "{identity}").unwrap();
        }
        Client::new(BufReader::new(ours), writer)
    }

    /// Sends `request` and gathers what comes back.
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

    pub(super) fn allow(root: &Path, rules: Value) {
        fs::create_dir_all(root.join("etc/wrath")).unwrap();
        fs::write(root.join(ALLOW_FILE), json!({ "allow": rules }).to_string()).unwrap();
    }

    #[test]
    fn what_the_running_wrath_prints_comes_back_as_it_goes_with_its_exit_status() {
        let root = machine();
        let mut client = connect(root.path(), Opened::Root, None);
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
        let mut ops = connect(root.path(), Opened::Starmole, laptop(&[], &["ops"]));
        assert_eq!(call(&mut ops, json!({ "verb": "status" })).1.exit, 3);
        let (said, ended) = call(&mut ops, json!({ "verb": "keep" }));
        assert!(said.is_empty());
        assert_eq!(
            ended.error.as_deref(),
            Some(
                "laptop (mr9k) may not `keep` here; the machine's configuration allows it with \
                 `[agent] allow = [{ from = \"name:laptop\", verbs = [\"push\"] }]`"
            )
        );
        let (said, _) = call(&mut ops, json!({ "verb": "hello" }));
        assert_eq!(
            said,
            [Said::Data(
                json!({ "protocol": PROTOCOL, "format": 1, "verbs": ["facts", "attest", "status"] })
            )]
        );

        let mut admin = connect(root.path(), Opened::Starmole, laptop(&["admin"], &[]));
        assert_eq!(call(&mut admin, json!({ "verb": "keep" })).1.exit, 3);

        let mut nobody = connect(root.path(), Opened::Starmole, laptop(&["dev"], &["dev"]));
        assert_eq!(call(&mut nobody, json!({ "verb": "status" })).1.exit, 1);
    }

    #[test]
    fn push_gives_every_verb_that_runs_a_system_the_caller_chooses_and_nothing_else_does() {
        let root = machine();
        allow(
            root.path(),
            json!([
                { "from": "tag:admin", "verbs": ["push"] },
                { "from": "group:ops", "verbs": ["send", "apply", "keep", "rollback", "have"] },
            ]),
        );
        let mut admin = connect(root.path(), Opened::Starmole, laptop(&["admin"], &[]));
        let (said, _) = call(&mut admin, json!({ "verb": "hello" }));
        assert_eq!(
            said,
            [Said::Data(json!({
                "protocol": PROTOCOL,
                "format": 1,
                "verbs": ["operation", "have", "send", "apply", "keep", "rollback"],
            }))]
        );
        assert_eq!(call(&mut admin, json!({ "verb": "reboot" })).1.exit, 1);

        let mut ops = connect(root.path(), Opened::Starmole, laptop(&[], &["ops"]));
        for verb in PUSHING {
            let (_, ended) = call(&mut ops, json!({ "verb": verb }));
            assert_eq!(ended.exit, 1, "{verb}");
            assert!(
                ended.error.unwrap().contains("verbs = [\"push\"]"),
                "{verb}"
            );
        }
    }

    #[test]
    fn whoever_may_read_facts_may_ask_the_tpm_to_prove_itself() {
        let root = machine();
        allow(
            root.path(),
            json!([{ "from": "group:ops", "verbs": ["facts"] }]),
        );
        let mut ops = connect(root.path(), Opened::Starmole, laptop(&[], &["ops"]));
        let (said, ended) = call(&mut ops, json!({ "verb": "attest" }));
        assert_eq!(ended.exit, 0, "{:?}", ended.error);
        assert_eq!(said, [Said::Data(json!({ "tpm": false }))]);

        fs::create_dir_all(root.path().join("dev")).unwrap();
        fs::write(root.path().join("dev/tpmrm0"), "").unwrap();
        let (_, ended) = call(&mut ops, json!({ "verb": "attest" }));
        assert_eq!(
            ended.error.as_deref(),
            Some("this machine has a TPM, and no tpm2-tools to prove it with")
        );

        let mut dev = connect(root.path(), Opened::Starmole, laptop(&[], &["dev"]));
        let (_, ended) = call(&mut dev, json!({ "verb": "attest" }));
        assert!(ended.error.unwrap().contains("verbs = [\"facts\"]"));
    }

    #[test]
    fn without_rules_a_calling_machine_may_do_nothing() {
        let root = machine();
        let mut client = connect(root.path(), Opened::Starmole, laptop(&["admin"], &["ops"]));
        let (said, _) = call(&mut client, json!({ "verb": "hello" }));
        assert_eq!(
            said,
            [Said::Data(
                json!({ "protocol": PROTOCOL, "format": 1, "verbs": [] })
            )]
        );
        assert_eq!(call(&mut client, json!({ "verb": "facts" })).1.exit, 1);
    }

    #[test]
    fn a_starmole_stream_without_an_identity_line_is_not_served() {
        let root = machine();
        let (theirs, mut ours) = UnixStream::pair().unwrap();
        writeln!(ours, "{{\"verb\":\"status\"}}").unwrap();
        let output = theirs.try_clone().unwrap();
        let served = serve(
            root.path(),
            Opened::Starmole,
            BufReader::new(theirs),
            output,
        );
        assert_eq!(
            served,
            Err("the identity line names no `node`: {\"verb\":\"status\"}".into())
        );
    }

    #[test]
    fn an_identity_line_with_fields_this_wrath_doesnt_know_is_read_all_the_same() {
        let caller = Caller::from_identity(
            r#"{"v":1,"node":"abc","name":"laptop","tags":["admin"],"since":"2026-12-12"}"#,
        )
        .unwrap();
        assert_eq!(
            (caller.node.as_str(), caller.name.as_str()),
            ("abc", "laptop")
        );
        assert_eq!(caller.tags, ["admin"]);
    }

    #[test]
    fn an_identity_line_of_a_version_this_wrath_doesnt_know_is_refused() {
        let error = Caller::from_identity(r#"{"v":2,"node":"abc"}"#)
            .err()
            .unwrap();
        assert_eq!(
            error,
            "the identity line is version 2, and this wrath reads version 1: \
             {\"v\":2,\"node\":\"abc\"}"
        );
        assert!(Caller::from_identity(r#"{"v":1,"node":"abc"}"#).is_ok());
        let line =
            r#"{"v":1,"node":"abc","name":"desk","tags":["ops"],"user":"ann","groups":["dev"]}"#;
        let caller = Caller::from_identity(line).unwrap();
        let names: Vec<String> = serde_json::from_str(&caller.names()).unwrap();
        assert_eq!(
            names,
            ["name:desk", "node:abc", "user:ann", "group:dev", "tag:ops"]
        );
        assert!(names.iter().all(|name| caller.is(name)));
    }

    #[test]
    fn an_identity_line_that_isnt_json_is_shown_in_the_error_cut_short() {
        let line = format!("not json {}", "x".repeat(400));
        let error = Caller::from_identity(&line).err().unwrap();
        assert!(
            error.starts_with("the identity line isn't JSON ("),
            "{error}"
        );
        assert!(error.ends_with("…"), "{error}");
        assert!(error.len() < 300, "{error}");
    }

    #[test]
    fn an_unknown_verb_or_a_line_that_isnt_a_request_is_refused_and_the_stream_goes_on() {
        let root = machine();
        let mut client = connect(root.path(), Opened::Root, None);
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
        let mut client = connect(root.path(), Opened::Root, None);
        let (said, _) = call(&mut client, json!({ "verb": "facts" }));
        let [Said::Data(facts)] = said.as_slice() else {
            panic!("{said:?}")
        };
        assert_eq!(facts["model"], "{\"the\":\"model\"}");
        assert!(facts["running"].as_str().unwrap().ends_with("-running"));
        assert_eq!(facts["machine"], Value::Null);
        assert_eq!(facts["unfinished"], Value::Null);
        assert_eq!(facts["format"], crate::generations::JSON_FORMAT);
    }

    /// An archive as `--host` sends it: a system in `store`, and a record of its build.
    fn archive() -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("store").join(SYSTEM);
        fake_wrath(&system, 0);
        fs::set_permissions(system.join("bin/wrath"), fs::Permissions::from_mode(0o4777)).unwrap();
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
        let mut client = connect(root.path(), Opened::Root, None);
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
        let mode = fs::metadata(&wrath).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o7777,
            0o755,
            "no setuid bit or write for others comes along"
        );
        let (said, ended) = call(
            &mut client,
            json!({ "verb": "apply", "system": SYSTEM, "how": "try", "seconds": 60 }),
        );
        assert!(said.contains(&Said::Out(format!(
            "{} try --yes --for 60s /wrath/store/{SYSTEM}",
            fs::canonicalize(&wrath).unwrap().display()
        ))));
        assert_eq!(ended.exit, 0);
    }

    /// An archive of a package moved to the path its contents name, and the record of its build
    /// that names it, with `tamper` done to the package after it was moved.
    fn addressed_archive(tamper: impl FnOnce(&Path)) -> (Vec<u8>, String) {
        let dir = tempfile::tempdir().unwrap();
        let built = StorePath::from_hash(&format!("{}-hello-1.0", "1".repeat(40)));
        let lab = wrath_build::store::Lab::new(dir.path());
        let bin = lab.on_host(&built).join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("hello"), format!("#!{}/bin/sh\n", built.inside())).unwrap();
        let address = wrath_build::content::address(&lab, &built).unwrap();
        assert_ne!(address, built);
        tamper(&lab.on_host(&address));
        fs::create_dir_all(dir.path().join("fixed")).unwrap();
        let record = format!("{}-built", "2".repeat(40));
        let names = format!("out={}", address.hash());
        fs::write(dir.path().join("fixed").join(record), names).unwrap();
        let mut archive = tar::Builder::new(Vec::new());
        for kind in ["store", "fixed"] {
            archive.append_dir_all(kind, dir.path().join(kind)).unwrap();
        }
        (archive.into_inner().unwrap(), address.hash().to_owned())
    }

    #[test]
    fn a_sent_path_its_build_record_names_is_taken_only_when_it_holds_what_its_name_says() {
        let root = machine();
        let mut client = connect(root.path(), Opened::Root, None);
        let (archive, name) = addressed_archive(|_| {});
        assert_eq!(client.send(&mut archive.as_slice()).unwrap().exit, 0);
        assert!(root.path().join("wrath/store").join(&name).is_dir());

        let root = machine();
        let mut client = connect(root.path(), Opened::Root, None);
        let (archive, name) =
            addressed_archive(|path| fs::write(path.join("bin/hello"), "#!/bin/evil\n").unwrap());
        let ended = client.send(&mut archive.as_slice()).unwrap();
        assert_eq!(
            ended.error,
            Some(format!(
                "what was sent as {name} doesn't hold what its name says, so none of it was taken"
            ))
        );
        assert!(!root.path().join("wrath/store").join(&name).exists());
        assert!(!root.path().join("wrath/work/fixed").exists());
    }

    #[test]
    fn only_a_system_in_the_store_is_switched_to() {
        let root = machine();
        let mut client = connect(root.path(), Opened::Root, None);
        let missing = format!("{SYSTEM} isn't a system in the store here; send it first");
        for (system, error) in [
            ("../../bin", "`apply` names a system in the store"),
            (SYSTEM, missing.as_str()),
        ] {
            let (_, ended) = call(&mut client, json!({ "verb": "apply", "system": system }));
            assert_eq!(ended.error.as_deref(), Some(error));
        }
    }

    /// A configuration of one file, packed as `install --host` sends it.
    fn packed_config() -> String {
        use base64::Engine;
        let mut packed = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let text = b"[system]\nhostname = \"n1\"\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        packed
            .append_data(&mut header, "system.toml", &text[..])
            .unwrap();
        let packed = packed.into_inner().unwrap().finish().unwrap();
        base64::engine::general_purpose::STANDARD.encode(packed)
    }

    #[test]
    fn an_install_runs_the_sent_systems_wrath_with_what_it_carries_where_only_root_reads_it() {
        let root = machine();
        let system = root.path().join("wrath/store").join(SYSTEM);
        fake_wrath(&system, 0);
        let mut client = connect(root.path(), Opened::Root, None);
        let request = json!({
            "verb": "install", "id": "in-1", "system": SYSTEM, "config": packed_config(),
            "name": "n1", "disks": ["/dev/vda"], "wipe": true,
            "keys": { "ssh_host_ed25519_key": "aG9zdCBrZXk=" },
            "passphrase": "correct horse", "join": "starmole1:abc",
        });
        let (said, ended) = call(&mut client, request);
        assert_eq!(ended.exit, 0, "{said:?}");
        let wrath = fs::canonicalize(system.join("bin/wrath")).unwrap();
        let given = "/run/wrath/install-in-1";
        assert!(said.contains(&Said::Out(format!(
            "{} install --yes --config {given}/config --built=/wrath/store/{SYSTEM} \
             --keys={given}/keys --name=n1 --disk=/dev/vda --passphrase-file={given}/passphrase \
             --join={given}/join --wipe",
            wrath.display()
        ))));
        // What it was given is kept from everyone else, and out of the operation's record.
        let dir = root.path().join(&given[1..]);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        let key = dir.join("keys/ssh_host_ed25519_key");
        assert_eq!(fs::read_to_string(&key).unwrap(), "host key");
        assert_eq!(mode(&key), 0o600);
        assert_eq!(
            fs::read_to_string(dir.join("passphrase")).unwrap(),
            "correct horse"
        );
        assert_eq!(
            fs::read_to_string(dir.join("join")).unwrap(),
            "starmole1:abc"
        );
        assert!(dir.join("config/system.toml").is_file());
        let record = fs::read_to_string(root.path().join("wrath/operations/in-1.json")).unwrap();
        for secret in [
            "host key",
            "aG9zdCBrZXk=",
            "correct horse",
            "starmole1",
            "config",
        ] {
            assert!(!record.contains(secret), "{secret} in {record}");
        }
        // Its unit's end takes it away.
        forget_install(root.path(), "in-1");
        assert!(!dir.exists());
    }

    #[test]
    fn an_install_is_refused_on_an_installed_machine_and_for_a_key_install_doesnt_place() {
        let root = machine();
        let system = root.path().join("wrath/store").join(SYSTEM);
        fake_wrath(&system, 0);
        let mut client = connect(root.path(), Opened::Root, None);
        let request = |id: &str, key: &str| {
            json!({
                "verb": "install", "id": id, "system": SYSTEM, "config": packed_config(),
                "keys": { key: "aG9zdCBrZXk=" },
            })
        };
        let (_, ended) = call(&mut client, request("in-2", "authorized_keys"));
        assert_eq!(
            ended.error.as_deref(),
            Some("`authorized_keys` isn't a key install places")
        );
        assert!(!root.path().join("run/wrath/install-in-2").exists());
        let (_, ended) = call(
            &mut client,
            json!({ "verb": "install", "system": "../bin" }),
        );
        assert_eq!(
            ended.error.as_deref(),
            Some("`install` names a system in the store")
        );

        let machine_file = root.path().join(&crate::machine::MACHINE_FILE[1..]);
        fs::create_dir_all(machine_file.parent().unwrap()).unwrap();
        fs::write(&machine_file, "name = \"n1\"\n").unwrap();
        let (_, ended) = call(&mut client, request("in-3", "ssh_host_ed25519_key"));
        assert!(
            ended.error.unwrap().contains("installed already"),
            "an installed machine is wiped some other way"
        );
    }

    #[test]
    fn the_install_grant_sends_and_installs_and_switches_nothing() {
        let root = machine();
        allow(
            root.path(),
            json!([{ "from": "group:ops", "verbs": ["install"] }]),
        );
        let mut ops = connect(root.path(), Opened::Starmole, laptop(&[], &["ops"]));
        let (said, _) = call(&mut ops, json!({ "verb": "hello" }));
        assert_eq!(
            said,
            [Said::Data(json!({
                "protocol": PROTOCOL, "format": 1, "verbs": ["have", "send", "install"],
            }))]
        );
        for verb in ["apply", "keep", "rollback", "reboot"] {
            assert_eq!(call(&mut ops, json!({ "verb": verb })).1.exit, 1, "{verb}");
        }
        // push doesn't give it either.
        allow(
            root.path(),
            json!([{ "from": "group:ops", "verbs": ["push"] }]),
        );
        let mut ops = connect(root.path(), Opened::Starmole, laptop(&[], &["ops"]));
        let (_, ended) = call(&mut ops, json!({ "verb": "install" }));
        assert!(ended.error.unwrap().contains("verbs = [\"install\"]"));
    }

    #[test]
    fn a_reset_needs_its_grant_a_base_and_keys_to_check_the_request_with() {
        let root = machine();
        allow(
            root.path(),
            json!([{ "from": "group:ops", "verbs": ["reset"] }]),
        );
        let mut ops = connect(root.path(), Opened::Starmole, laptop(&[], &["ops"]));
        let (said, _) = call(&mut ops, json!({ "verb": "hello" }));
        assert_eq!(
            said,
            [Said::Data(
                json!({ "protocol": PROTOCOL, "format": 1, "verbs": ["reset"] })
            )]
        );
        let reset = json!({ "verb": "reset", "request": "{}", "signature": "" });
        let (_, ended) = call(&mut ops, reset.clone());
        assert!(ended.error.unwrap().contains("no base to reset from"));
        let entries = root.path().join("boot/loader/entries");
        fs::create_dir_all(&entries).unwrap();
        fs::write(entries.join("base.conf"), "title base\n").unwrap();
        let (_, ended) = call(&mut ops, reset);
        assert!(ended.error.unwrap().contains("agent.reset_signed_by"));
        assert!(!root.path().join("boot/EFI/base/reset").exists());
    }

    #[test]
    fn a_switch_runs_as_its_own_unit_with_a_record_and_the_same_id_runs_it_once() {
        let root = machine();
        let mut client = connect(root.path(), Opened::Root, None);
        let request = json!({ "verb": "keep", "id": "retry-1" });
        let (said, ended) = call(&mut client, request.clone());
        assert_eq!(ended.exit, 3);
        let ran = fs::read_to_string(root.path().join("systemd-run.log")).unwrap();
        let wrath = fs::canonicalize(root.path().join("run/system/bin/wrath")).unwrap();
        assert_eq!(
            ran,
            format!(
                "--quiet --collect --service-type=exec --unit=wrath-op-retry-1.service \
                 --property=CPUWeight=20 --property=IOWeight=20 --setenv=WRATH_CALLER=root \
                 --setenv=WRATH_CALLER_IS=[\"root\"] \
                 --property=ExecStopPost={wrath} agent --ended retry-1 \
                 -- {wrath} keep\n",
                wrath = wrath.display()
            )
        );
        assert!(said.contains(&Said::Out(format!("{} keep", wrath.display()))));
        let Some(Said::Data(record)) = said.last() else {
            panic!("the record comes last: {said:?}");
        };
        assert_eq!(
            (
                &record["id"],
                &record["verb"],
                &record["state"],
                &record["exit"]
            ),
            (
                &json!("retry-1"),
                &json!("keep"),
                &json!("failed"),
                &json!(3)
            )
        );

        let (again, ended) = call(&mut client, request);
        assert_eq!(ended.exit, 3);
        assert_eq!(again, said);
        let ran_again = fs::read_to_string(root.path().join("systemd-run.log")).unwrap();
        assert_eq!(ran_again, ran, "the same id starts nothing");
    }

    #[test]
    fn a_command_a_module_adds_runs_for_whoever_may_run_it_by_name() {
        let root = machine();
        let system = fs::canonicalize(root.path().join("run/system")).unwrap();
        let listed = |operation: bool| json!({ "module": "disks", "operation": operation });
        let commands = json!({ "disks enroll": listed(false), "disks wipe": listed(true) });
        fs::write(
            system.join(wrath_build::graph::COMMANDS),
            commands.to_string(),
        )
        .unwrap();
        allow(
            root.path(),
            json!([
                { "from": "tag:ci", "verbs": ["command:disks enroll", "status"] },
                { "from": "tag:ops", "verbs": ["command:disks wipe"] },
            ]),
        );
        let mut ci = connect(root.path(), Opened::Starmole, laptop(&["ci"], &[]));
        let wrath = root.path().join("run/system/bin/wrath");
        let ask =
            |name: &str, args: Value| json!({ "verb": "command", "name": name, "args": args });

        let (said, ended) = call(
            &mut ci,
            ask("disks enroll", json!(["--now", "a b; reboot"])),
        );
        assert_eq!(ended.exit, 3, "the command's own exit");
        let ran = format!("{} disks enroll --now a b; reboot", wrath.display());
        assert!(said.contains(&Said::Out(ran)), "{said:?}");
        // A caller that doesn't know where the name ends sends the words as they were typed, and
        // is allowed by the command they turn out to name.
        let words = |words: &[&str]| json!({ "verb": "command", "words": words });
        let (as_typed, ended) = call(&mut ci, words(&["disks", "enroll", "--now", "a b; reboot"]));
        assert_eq!((as_typed.len(), ended.exit), (said.len(), 3));
        assert!(
            said.iter().all(|line| as_typed.contains(line)),
            "{as_typed:?}"
        );
        let (_, ended) = call(&mut ci, words(&["disks", "wipe"]));
        assert!(ended.error.unwrap().contains("command:disks wipe"));
        // What there is and isn't is only for those who may run it.
        let (_, ended) = call(&mut ci, words(&["disks", "gone"]));
        assert!(
            ended
                .error
                .unwrap()
                .contains("may not `command:disks gone`")
        );
        let (_, ended) = call(&mut ci, ask("disks enroll", json!("--now")));
        assert_eq!(
            ended.error.as_deref(),
            Some("a command's `args` are a list of strings")
        );

        let (_, ended) = call(&mut ci, ask("disks wipe", Value::Null));
        assert_eq!(ended.exit, 1);
        let refused = ended.error.unwrap();
        assert!(
            refused.contains("verbs = [\"command:disks wipe\"]"),
            "{refused}"
        );
        let (said, _) = call(&mut ci, json!({ "verb": "hello" }));
        assert!(format!("{said:?}").contains("\"command\""), "{said:?}");

        // Whoever may run one that's an operation may follow it again, and nobody else.
        let mut ops = connect(root.path(), Opened::Starmole, laptop(&["ops"], &[]));
        let mut wipe = ask("disks wipe", Value::Null);
        wipe["id"] = json!("wipe1");
        assert_eq!(call(&mut ops, wipe).1.exit, 3);
        let again = json!({ "verb": "operation", "id": "wipe1" });
        assert_eq!(call(&mut ops, again.clone()).1.error, None);
        let (_, ended) = call(&mut ci, again);
        assert!(
            ended
                .error
                .unwrap()
                .contains("may not `command:disks wipe`")
        );

        let mut admin = connect(root.path(), Opened::Root, None);
        let (said, ended) = call(&mut admin, ask("disks wipe", Value::Null));
        let Some(Said::Data(record)) = said.last() else {
            panic!("an operation ends with its record: {said:?}");
        };
        assert_eq!((record["verb"].as_str(), ended.exit), (Some("command"), 3));
        for gone in [ask("disks gone", Value::Null), words(&["disks", "gone"])] {
            let (_, ended) = call(&mut admin, gone);
            assert_eq!(
                ended.error.as_deref(),
                Some("there's no command `disks gone` here")
            );
        }
    }

    #[test]
    fn follow_catches_up_as_the_upgrade_timer_would_and_gives_nothing_more() {
        let root = machine();
        allow(
            root.path(),
            json!([{ "from": "tag:ci", "verbs": ["follow", "status"] }]),
        );
        let mut ci = connect(root.path(), Opened::Starmole, laptop(&["ci"], &[]));
        let (said, ended) = call(&mut ci, json!({ "verb": "follow" }));
        assert_eq!(ended.exit, 3);
        let wrath = fs::canonicalize(root.path().join("run/system/bin/wrath")).unwrap();
        assert!(said.contains(&Said::Out(format!("{} apply --automatic", wrath.display()))));
        let Some(Said::Data(record)) = said.last() else {
            panic!("the record comes last: {said:?}");
        };
        assert_eq!(record["verb"], "follow");
        for verb in ["send", "apply", "keep", "rollback", "reboot"] {
            let (_, ended) = call(&mut ci, json!({ "verb": verb }));
            assert_eq!(ended.exit, 1, "{verb}");
        }
        let again = json!({ "verb": "operation", "id": record["id"] });
        assert_eq!(call(&mut ci, again).0.last(), said.last());
    }

    #[test]
    fn a_caller_that_lost_its_connection_reads_the_operation_past_what_it_saw() {
        let root = machine();
        let mut client = connect(root.path(), Opened::Root, None);
        let (said, _) = call(&mut client, json!({ "verb": "keep", "id": "op1" }));
        let (rest, ended) = call(
            &mut client,
            json!({ "verb": "operation", "id": "op1", "skip": 1 }),
        );
        assert_eq!(ended.exit, 3);
        assert_eq!(rest.len(), said.len() - 1);
        assert_eq!(rest.last(), said.last());

        for (id, error) in [
            (json!("nothing"), "there's no operation nothing"),
            (json!("../x"), "`operation` names an operation's `id`"),
        ] {
            let (_, ended) = call(&mut client, json!({ "verb": "operation", "id": id }));
            assert_eq!(ended.error.as_deref(), Some(error));
        }
        // One the machine went down under says it runs, and nothing does.
        let record = operation::started("cut", "keep", "laptop", &Value::Null);
        operation::write(root.path(), &record).unwrap();
        let (_, ended) = call(&mut client, json!({ "verb": "keep", "id": "cut" }));
        assert!(
            ended
                .error
                .unwrap()
                .contains("the machine went down while it ran")
        );
        let (_, ended) = call(&mut client, json!({ "verb": "keep", "id": "a b" }));
        assert!(ended.error.unwrap().contains("letters, digits and dashes"));
    }

    #[test]
    fn a_kind_of_status_is_read_by_whoever_a_rule_names_for_it() {
        let root = machine();
        for kind in ["kubernetes", "disks"] {
            let dir = root.path().join("run/wrath/status").join(kind);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("status.json"), "{\"message\":\"fine\"}").unwrap();
        }
        allow(
            root.path(),
            json!([{ "from": "tag:ci", "verbs": ["get:disks"] }]),
        );
        let mut ci = connect(root.path(), Opened::Starmole, laptop(&["ci"], &[]));
        let disks = Said::Data(json!({ "disks": { "message": "fine" } }));
        for request in [
            json!({ "verb": "get" }),
            json!({ "verb": "get", "kind": "disks" }),
        ] {
            assert_eq!(call(&mut ci, request).0.last(), Some(&disks));
        }
        let (_, ended) = call(&mut ci, json!({ "verb": "get", "kind": "kubernetes" }));
        assert!(
            ended
                .error
                .unwrap()
                .contains("may not `get:kubernetes` here")
        );
    }

    #[test]
    fn units_say_which_failed_and_how_one_unit_is_and_a_bundle_has_it_all() {
        let root = machine();
        let mut client = connect(root.path(), Opened::Root, None);
        let failed = json!([{ "unit": "broken.service", "active": "failed" }]);
        let (said, ended) = call(&mut client, json!({ "verb": "units" }));
        assert_eq!((said, ended.exit), (vec![Said::Data(failed.clone())], 0));

        let (said, ended) = call(
            &mut client,
            json!({ "verb": "units", "unit": "broken.service" }),
        );
        assert_eq!(
            said,
            [Said::Out(
                "status of status --no-pager --full --lines=50 -- broken.service".into()
            )]
        );
        assert_eq!(ended.exit, 0, "a failed unit is an answer");
        let (_, ended) = call(&mut client, json!({ "verb": "units", "unit": "--all" }));
        assert_eq!(ended.error.as_deref(), Some("`--all` isn't a unit's name"));

        let (said, ended) = call(&mut client, json!({ "verb": "bundle" }));
        assert_eq!(ended.exit, 0);
        let [Said::Data(bundle)] = said.as_slice() else {
            panic!("a bundle is one piece of data: {said:?}");
        };
        assert_eq!(bundle["format"], crate::generations::JSON_FORMAT);
        assert_eq!(bundle["failed"], failed);
        assert_eq!(bundle["facts"]["model"], "{\"the\":\"model\"}");
        assert!(bundle["status"]["error"].is_string(), "{bundle}");
        assert_eq!(bundle["boots"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn the_kernel_log_is_of_the_boot_asked_for() {
        let root = machine();
        let agent = Agent {
            root: root.path().to_owned(),
            caller: Caller::default(),
            rules: Vec::new(),
            building: Building::Yes,
        };
        let args = |request: Value| -> Vec<String> {
            agent
                .dmesg(&request)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            args(json!({})),
            [
                "--no-pager",
                "--output=short-iso",
                "--dmesg",
                "--boot=0",
                "--lines=500"
            ]
        );
        assert_eq!(
            args(json!({ "boot": -1, "lines": 20 }))[3..],
            ["--boot=-1", "--lines=20"]
        );
    }

    #[test]
    fn logs_take_only_a_units_name() {
        let root = machine();
        let agent = Agent {
            root: root.path().to_owned(),
            caller: Caller::default(),
            rules: Vec::new(),
            building: Building::Yes,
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
        use std::ffi::OsStr;
        let root = machine();
        let agent = Agent {
            root: root.path().to_owned(),
            caller: Caller::from_identity(&laptop(&[], &[]).unwrap().to_string()).unwrap(),
            rules: Vec::new(),
            building: Building::Yes,
        };
        let command = agent.wrath();
        let envs: Vec<_> = command.get_envs().collect();
        assert_eq!(
            envs,
            [
                (
                    OsStr::new(crate::switching::CALLER),
                    Some(OsStr::new("laptop (mr9k)"))
                ),
                (
                    OsStr::new(crate::switching::CALLER_IS),
                    Some(OsStr::new(r#"["name:laptop","node:abcd","user:mr9k"]"#))
                ),
            ]
        );
    }

    const JQ: &str = "0123456789abcdef0123456789abcdef01234567-jq-1.8.1";

    /// A machine with people and a service account, whose running wrath provides `jq` after a
    /// line of progress, and writes down how it was asked in `asked`.
    fn with_people() -> tempfile::TempDir {
        let root = machine();
        let etc = root.path().join("etc");
        fs::create_dir_all(&etc).unwrap();
        fs::write(
            etc.join("passwd"),
            "root:x:0:0:root:/root:/bin/sh\nmr9k:x:1000:100::/home/mr9k:/bin/sh\n\
             svc:x:990:990::/:/bin/sh\n",
        )
        .unwrap();
        fs::write(
            etc.join("group"),
            "users:x:100:\nwheel:x:10:mr9k\nsvc:x:990:\n",
        )
        .unwrap();
        let wrath = fs::canonicalize(root.path().join("run/system/bin/wrath")).unwrap();
        let asked = root.path().join("asked");
        crate::fake_program(
            &wrath,
            &format!(
                "#!/bin/sh\necho \"$*\" > {}\necho '  fetch  jq' >&2\n\
                 echo '{{\"jq\": \"/wrath/store/{JQ}\"}}'\n",
                asked.display()
            ),
        );
        allow(
            root.path(),
            json!([{ "from": "local-group:users", "verbs": ["hello", "provide"] }]),
        );
        root
    }

    fn hello(client: &mut Connected) -> Value {
        let (said, _) = call(client, json!({ "verb": "hello" }));
        let [Said::Data(data)] = said.as_slice() else {
            panic!("{said:?}")
        };
        data["verbs"].clone()
    }

    #[test]
    fn a_local_user_is_named_and_grouped_by_the_machine() {
        let root = with_people();
        let mr9k = Caller::local(root.path(), 1000);
        assert_eq!(mr9k.name, "mr9k");
        assert_eq!(mr9k.groups, ["users", "wheel"]);
        assert_eq!(mr9k.describe(), "local:mr9k");
        let unknown = Caller::local(root.path(), 4242);
        assert_eq!((unknown.name.as_str(), unknown.groups.len()), ("4242", 0));
    }

    #[test]
    fn local_rules_are_for_local_users_and_machine_rules_for_machines() {
        let root = with_people();
        let mut mr9k = connect(root.path(), Opened::Local(1000), None);
        assert_eq!(hello(&mut mr9k), json!(["provide"]));
        let mut svc = connect(root.path(), Opened::Local(990), None);
        assert_eq!(hello(&mut svc), json!([]));
        let (_, ended) = call(&mut svc, json!({ "verb": "provide", "packages": ["jq"] }));
        assert_eq!(
            ended.error.as_deref(),
            Some(
                "local:svc may not `provide` here; the machine's configuration allows it with \
                 `[agent] allow = [{ from = \"local:svc\", verbs = [\"provide\"] }]`"
            )
        );
        // A machine whose certificate says `users` is still a machine.
        let mut laptop = connect(root.path(), Opened::Starmole, laptop(&[], &["users"]));
        assert_eq!(hello(&mut laptop), json!([]));
        allow(
            root.path(),
            json!([{ "from": "group:users", "verbs": ["provide"] }]),
        );
        let mut mr9k = connect(root.path(), Opened::Local(1000), None);
        assert_eq!(hello(&mut mr9k), json!([]));
    }

    #[test]
    fn provide_has_the_running_wrath_fetch_for_the_caller_and_says_where_it_went() {
        let root = with_people();
        let mut mr9k = connect(root.path(), Opened::Local(1000), None);
        let (said, ended) = call(
            &mut mr9k,
            json!({ "verb": "provide", "packages": ["jq"], "keep": "/home/mr9k/p/.wrath/shell" }),
        );
        assert_eq!(
            ended,
            Ended {
                exit: 0,
                error: None
            }
        );
        assert_eq!(
            said,
            [
                Said::Err("  fetch  jq".into()),
                Said::Data(json!({ "jq": format!("/wrath/store/{JQ}") }))
            ]
        );
        let asked = fs::read_to_string(root.path().join("asked")).unwrap();
        assert_eq!(
            asked,
            "provide --uid 1000 --keep /home/mr9k/p/.wrath/shell -- jq\n"
        );
        let turns = root.path().join(crate::roots::ROOTS).join("1000");
        let mode = fs::metadata(turns).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn provide_only_fetches_where_the_configuration_says_so() {
        let root = with_people();
        fs::write(
            root.path().join(ALLOW_FILE),
            json!({
                "allow": [{ "from": "local:mr9k", "verbs": ["provide"] }],
                "provide": { "build": "fetched" },
            })
            .to_string(),
        )
        .unwrap();
        let mut mr9k = connect(root.path(), Opened::Local(1000), None);
        call(
            &mut mr9k,
            json!({ "verb": "provide", "packages": ["wrath#jq"] }),
        );
        let asked = fs::read_to_string(root.path().join("asked")).unwrap();
        assert_eq!(asked, "provide --uid 1000 --fetch-only -- wrath#jq\n");
    }

    #[test]
    fn provide_takes_names_and_nothing_a_command_line_could_mistake() {
        let root = with_people();
        let mut mr9k = connect(root.path(), Opened::Local(1000), None);
        for packages in [
            json!([]),
            json!(["--uid=0"]),
            json!(["jq x"]),
            json!(["../jq"]),
        ] {
            let (_, ended) = call(
                &mut mr9k,
                json!({ "verb": "provide", "packages": packages }),
            );
            assert_eq!(ended.exit, 1, "{packages}");
        }
        let (_, ended) = call(
            &mut mr9k,
            json!({ "verb": "provide", "packages": ["jq"], "keep": "relative/link" }),
        );
        assert_eq!(ended.error.as_deref(), Some("`keep` is an absolute path"));
        assert!(!root.path().join("asked").exists());
    }

    /// An agent listening at a socket in `dir`, serving `root` for the local user `uid`.
    fn listening(dir: &Path, root: &Path, uid: u32) -> PathBuf {
        let socket = dir.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let root = root.to_owned();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let output = stream.try_clone().unwrap();
            serve(&root, Opened::Local(uid), BufReader::new(stream), output)
        });
        socket
    }

    #[test]
    fn a_user_who_cant_write_the_store_gets_packages_through_the_agent() {
        let root = with_people();
        let dir = tempfile::tempdir().unwrap();
        let socket = listening(dir.path(), root.path(), 1000);
        let paths = provide_through(&socket, &["jq".into()], None).unwrap();
        assert_eq!(paths, [StorePath::from_hash(JQ)]);

        fs::create_dir(dir.path().join("svc")).unwrap();
        let refused = listening(&dir.path().join("svc"), root.path(), 990);
        let error = provide_through(&refused, &["jq".into()], None).unwrap_err();
        assert!(
            error.starts_with("local:svc may not `provide` here"),
            "{error}"
        );
    }

    #[test]
    fn without_an_agent_or_with_an_older_one_the_error_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let error = provide_through(&dir.path().join("none"), &["jq".into()], None).unwrap_err();
        assert!(error.contains("the `agent` module"), "{error}");

        let socket = dir.path().join("old.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            writeln!(
                stream,
                "{}",
                json!({ "exit": 2, "error": "there's no verb `provide`" })
            )
            .unwrap();
        });
        let error = provide_through(&socket, &["jq".into()], None).unwrap_err();
        assert!(error.contains("older than this wrath"), "{error}");
    }

    #[test]
    fn a_person_stores_a_tree_they_worked_out_and_it_is_kept_for_them() {
        let root = with_people();
        allow(
            root.path(),
            json!([{ "from": "local-group:users", "verbs": ["provide", "store"] }]),
        );
        let text = "a = 1\n";
        let object = wrath_build::graph::object_name(text.as_bytes());
        let entries = json!({ "files/.config/app.toml": {
            "kind": "file", "mode": 0o644, "object": object } });
        let mut objects = serde_json::Map::new();
        objects.insert(object, json!(text));
        let dir = tempfile::tempdir().unwrap();
        let socket = listening(dir.path(), root.path(), 1000);
        let keep = Path::new("/home/mr9k/.local/state/wrath/home/generations/1");
        let path = store_through(&socket, "home", &entries, &objects, Some(keep)).unwrap();
        let stored = root.path().join("wrath/work/store").join(path.hash());
        assert_eq!(
            fs::read_to_string(stored.join("files/.config/app.toml")).unwrap(),
            text
        );
        let record = root
            .path()
            .join("wrath/work/roots/1000")
            .join(format!("{}.json", path.hash()));
        let record: Value = serde_json::from_str(&fs::read_to_string(record).unwrap()).unwrap();
        assert_eq!(record["paths"], json!([path.hash()]));
        assert_eq!(record["links"], json!([keep]));
        // It counts toward what they may store.
        assert_eq!(
            crate::roots::stored_trees(root.path(), 1000),
            std::slice::from_ref(&path)
        );

        // Someone the configuration doesn't allow, or a machine, can't.
        fs::create_dir(dir.path().join("svc")).unwrap();
        let svc = listening(&dir.path().join("svc"), root.path(), 990);
        let error = store_through(&svc, "home", &entries, &objects, None).unwrap_err();
        assert!(
            error.starts_with("local:svc may not `store` here"),
            "{error}"
        );
        allow(
            root.path(),
            json!([{ "from": "name:laptop", "verbs": ["store"] }]),
        );
        let mut laptop = connect(root.path(), Opened::Starmole, laptop(&[], &[]));
        let request = json!({ "verb": "store", "kind": "home", "entries": entries,
            "objects": objects });
        let (_, ended) = call(&mut laptop, request);
        assert!(ended.error.unwrap().contains("for people on this machine"));
    }

    #[test]
    fn a_person_who_has_stored_their_share_of_trees_stores_no_more() {
        assert_eq!(within_budget(10, 10), Ok(()));
        let refused = within_budget(11_000_000_000, 1_000_000_000).unwrap_err();
        assert!(
            refused.starts_with("you have 11 GB in trees stored here, and the most is 1.0 GB"),
            "{refused}"
        );
    }

    #[test]
    fn a_line_longer_than_the_agent_reads_is_refused() {
        let mut line = String::new();
        let mut input = BufReader::new(&b"short\nmuch too long\n"[..]);
        assert_eq!(read_line_capped(&mut input, &mut line, 8).unwrap(), 6);
        line.clear();
        let error = read_line_capped(&mut input, &mut line, 8).unwrap_err();
        assert_eq!(error.to_string(), "a line longer than 8 bytes");
    }

    #[test]
    fn the_agent_fetches_sets_from_the_web_or_the_configuration_and_nowhere_else() {
        for taken in [
            "jq",
            "wrath#jq",
            "grapes#jq",
            "acme#jq",
            "github:wrath-os/grapes/1d06008#helm",
            "https://example.com/set.tar.gz#jq",
        ] {
            assert_eq!(refused(taken, Building::Yes), None, "{taken}");
        }
        for (reference, why) in [
            ("path:/root/secrets#jq", "fetches sets from `github:`"),
            ("file:///etc#jq", "fetches sets from `github:`"),
            ("git+ssh://host/x#jq", "fetches sets from `github:`"),
            ("github:a/../../b#jq", "fetches sets from `github:`"),
            ("github:a/b#--help", "a package is named"),
            ("-u#jq", "fetches sets from `github:`"),
        ] {
            let refusal = refused(reference, Building::Yes).unwrap();
            assert!(refusal.contains(why), "{reference}: {refusal}");
        }
        assert_eq!(refused("grapes#jq", Building::System), None);
        let only = refused("github:a/b#jq", Building::System).unwrap();
        assert!(
            only.contains("only packages its running system's grapes has"),
            "{only}"
        );
    }
}
