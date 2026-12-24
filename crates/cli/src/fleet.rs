//! `wrath machines` on its own: every machine asked how it is, all at once, with a line for each
//! and one for each cluster they make (decision 0074). They answer `status` and `get` through
//! their agents, so each decides what it tells whom.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::generations::JSON_FORMAT;
use crate::host::Remote;
use crate::kinds::short;
use crate::machine::MACHINES;
use crate::machines::PENDING;

/// How long each machine gets to answer.
const PATIENCE: Duration = Duration::from_secs(20);

/// What a machine that was reached said.
struct Said {
    /// Its `status --json`, or why it didn't give it.
    status: Result<Value, String>,
    /// What its services say of themselves, by kind, as far as it tells.
    kinds: Value,
}

/// How a machine is, with what there is to say of it.
#[derive(Debug, PartialEq)]
enum How {
    Well,
    /// Nothing is wrong, and something is still to happen.
    Waits(String),
    Unwell(String),
    /// It can't be asked.
    Silent(String),
    /// It was reached and doesn't say.
    Unknown(String),
}

/// A machine's line.
struct Line {
    name: String,
    role: String,
    runs: String,
    how: How,
    /// Its tags in starmole.
    tags: Value,
}

/// Prints how each machine that `machines.toml` in `config` lists is, or without one those
/// starmole knows, and how their clusters are.
pub fn show(config: Option<&Path>, as_json: bool) -> Result<ExitCode, String> {
    let known = crate::machines::known();
    let machines = to_ask(config, known.as_ref())?;
    crate::host::say_nothing_of_how();
    let names: Vec<String> = machines.iter().map(|(name, _)| name.clone()).collect();
    let answers = crate::host::ask_each(&names, PATIENCE, ask);
    let now = crate::machines::now();
    let lines: Vec<Line> = machines
        .into_iter()
        .zip(&answers)
        .map(|((name, role), answer)| Line {
            runs: answer.as_ref().map(runs).unwrap_or_default(),
            how: match answer {
                Ok(said) => how(said),
                Err(why) => How::Silent(silent(&name, known.as_ref().ok(), why, now)),
            },
            tags: known
                .as_ref()
                .ok()
                .and_then(|known| peer(known, &name))
                .map(|peer| peer["tags"].clone())
                // A starmole before 0.3.4 says none.
                .filter(Value::is_array)
                .unwrap_or_else(|| json!([])),
            name,
            role,
        })
        .collect();
    let clusters = clusters(names.iter().zip(&answers));
    if as_json {
        let machines: Vec<Value> = lines.iter().zip(&answers).map(as_data).collect();
        let clusters: Vec<Value> = clusters.iter().map(Cluster::as_data).collect();
        let all = json!({ "format": JSON_FORMAT, "machines": machines, "clusters": clusters });
        let text = serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?;
        println!("{}", harmless(&text));
        return Ok(ExitCode::SUCCESS);
    }
    if lines.is_empty() {
        println!("no machines yet");
    }
    print!("{}", table(&lines, crate::style::stdout()));
    if !clusters.is_empty() {
        println!();
    }
    for cluster in &clusters {
        println!("{cluster}");
    }
    Ok(ExitCode::SUCCESS)
}

/// `text`, JSON with what machines said in it, with the control characters JSON leaves as they are
/// escaped, since a terminal may act on them.
fn harmless(text: &str) -> String {
    let mut harmless = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() && c != '\n' {
            harmless += &format!("\\u{:04x}", u32::from(c));
        } else {
            harmless.push(c);
        }
    }
    harmless
}

/// The machines to ask, each by its name and role: those `machines.toml` in `config` lists, or
/// else those starmole knows and this one, whose roles nobody says.
fn to_ask(
    config: Option<&Path>,
    known: Result<&Value, &String>,
) -> Result<Vec<(String, String)>, String> {
    if let Some(config) = config.filter(|config| config.join(MACHINES).is_file()) {
        let listed = crate::machine::all_listed(config);
        let file = config.join(MACHINES);
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let entries: toml_edit::DocumentMut = text
            .parse()
            .map_err(|e| format!("{}: {e}", file.display()))?;
        if let Some((name, _)) = entries
            .iter()
            .find(|(name, _)| listed.iter().all(|listed| listed.name != *name))
        {
            return Err(format!(
                "{}: the entry `{name}` can't be read; `wrath check` says what's wrong with it",
                file.display()
            ));
        }
        return Ok(listed.into_iter().map(|m| (m.name, m.role)).collect());
    }
    let known = known.map_err(|why| {
        format!("there's no `machines.toml` to say which machines there are, and {why}")
    })?;
    let here = this_machine();
    let names: BTreeSet<&str> = peers(known)
        .filter_map(|peer| peer["name"].as_str())
        .filter(|name| !name.starts_with(PENDING))
        .chain(here.as_deref())
        .collect();
    let named = names
        .into_iter()
        .map(|name| (name.to_owned(), String::new()));
    Ok(named.collect())
}

fn peers(known: &Value) -> impl Iterator<Item = &Value> {
    known["peers"].as_array().into_iter().flatten()
}

/// The machine `name` as starmole knows it. One installed again may be there twice.
fn peer<'a>(known: &'a Value, name: &str) -> Option<&'a Value> {
    peers(known)
        .filter(|peer| peer["name"] == name)
        .max_by_key(|peer| (!peer["path"].is_null(), peer["last_seen"].as_u64()))
}

/// Asks the machine `name`, this one without leaving it.
fn ask(name: &str) -> Result<Said, String> {
    if let Some(said) = here(name) {
        return Ok(said);
    }
    let remote = Remote::unattended(name)?;
    remote.reach()?;
    let status = remote.status();
    // One whose services can't be heard may not be well, whatever its status says.
    Ok(match remote.kinds() {
        Ok(kinds) => Said { status, kinds },
        Err(why) => Said {
            status: Err(why),
            kinds: Value::Null,
        },
    })
}

/// This machine's name, when it runs a system wrath built.
fn this_machine() -> Option<String> {
    crate::switching::running_model()?;
    let given = crate::machine::Given::read(Path::new(crate::machine::MACHINE_FILE)).ok()?;
    crate::machine::name(&given)
}

/// What this machine says, when it's `name`.
fn here(name: &str) -> Option<Said> {
    if this_machine()? != name {
        return None;
    }
    let printed = Command::new(crate::host::RUNNING_WRATH)
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    Some(Said {
        status: serde_json::from_slice(&printed.stdout)
            .map_err(|e| format!("its status can't be read: {e}")),
        kinds: json!(crate::kinds::said(Path::new("/"))),
    })
}

/// The release the machine runs, or its generation when it came with none.
fn runs(said: &Said) -> String {
    let Ok(status) = &said.status else {
        return String::new();
    };
    match (status["release"].as_u64(), status["generation"].as_u64()) {
        (Some(release), _) => format!("release {release}"),
        (None, Some(generation)) => format!("generation {generation}"),
        (None, None) => String::new(),
    }
}

/// Why a service that `said` this of itself isn't well, when it isn't.
fn ailing(said: &Value) -> Option<&str> {
    let ails = said["healthy"] == false || said["late"] == true;
    ails.then(|| said["message"].as_str().unwrap_or("not healthy"))
}

/// How the machine that `said` this is, the worst first.
fn how(said: &Said) -> How {
    let status = match &said.status {
        Ok(status) => status,
        Err(why) => return How::Unknown(short(why)),
    };
    let failed = &status["boot_failed"];
    if !failed.is_null() && failed["at"].is_null() {
        return How::Unwell(short(&format!(
            "generation {} didn't boot, so {} runs",
            failed["generation"], failed["runs"]
        )));
    }
    let units: Vec<&str> = status["failed_units"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !units.is_empty() {
        return How::Unwell(short(&format!("{} failed", units.join(", "))));
    }
    for (kind, said) in said.kinds.as_object().into_iter().flatten() {
        if let Some(why) = ailing(said) {
            return How::Unwell(short(&format!("{kind}: {why}")));
        }
    }
    // One that goes first says what's wrong with a release, by checks of its own too.
    let release = &said.kinds["release"];
    if release["wrong"] == true {
        return How::Unwell(short(release["message"].as_str().unwrap_or_default()));
    }
    let upgrade = &status["upgrade"];
    let message = short(upgrade["message"].as_str().unwrap_or_default());
    let upgrade = upgrade["kind"].as_str().unwrap_or_default();
    if upgrade == "failed" {
        return How::Unwell(format!("its last upgrade failed: {message}"));
    }
    if status["trying"] == true {
        return How::Waits("trying a system it switches back from".into());
    }
    let next = &status["boots_next"];
    if !next.is_null() && *next != status["generation"] {
        return How::Waits(short(&format!("generation {next} starts at the next boot")));
    }
    match upgrade {
        "held" => How::Waits(format!("held: {message}")),
        "waiting" => How::Waits(message),
        _ => How::Well,
    }
}

/// What to say of the machine `name`, which couldn't be asked because of `why`, going by what
/// starmole knows of it.
fn silent(name: &str, known: Option<&Value>, why: &str, now: u64) -> String {
    let why = why.lines().rfind(|line| !line.trim().is_empty());
    let why = why.unwrap_or("no reason given").trim();
    // What wrath asked first over SSH says nothing here.
    let asked = format!("{name}: `id -u` failed");
    let why = why.strip_prefix(&asked).unwrap_or(why);
    let unreached = format!("{name} can't be reached through starmole: ");
    let why = why.strip_prefix(&unreached).unwrap_or(why);
    let why = match why.trim_start_matches([':', ' ']) {
        // ssh ended without a word, as when the other side closes the connection.
        ended if ended.starts_with("(exit status") => "SSH was cut off".to_owned(),
        why => short(why),
    };
    let Some(known) = known else {
        return format!("silent: {why}");
    };
    let Some(peer) = peer(known, name) else {
        return format!("never joined, and SSH fails: {why}");
    };
    if !peer["path"].is_null() {
        return format!("starmole reaches it, but its wrath doesn't answer: {why}");
    }
    match peer["last_seen"].as_u64() {
        Some(seen) => {
            let ago = crate::machines::ago(now.saturating_sub(seen));
            format!("silent, last seen {ago} ago")
        }
        None => "silent, never seen".into(),
    }
}

/// The lines as people read them, in columns.
fn table(lines: &[Line], color: bool) -> String {
    let width = |of: fn(&Line) -> &str| {
        let widths = lines.iter().map(|line| of(line).chars().count());
        widths.max().unwrap_or(0)
    };
    let (name, role, runs) = (width(|l| &l.name), width(|l| &l.role), width(|l| &l.runs));
    let line = |line: &Line| {
        let (code, how) = match &line.how {
            How::Well => ("32", "well".to_owned()),
            How::Waits(why) => ("33", why.clone()),
            How::Unwell(why) => ("31", format!("not well: {why}")),
            How::Silent(why) => ("31", why.clone()),
            How::Unknown(why) => ("33", format!("doesn't say: {why}")),
        };
        let how = if color {
            format!("\x1b[{code}m{how}\x1b[0m")
        } else {
            how
        };
        let columns = [(&line.name, name), (&line.role, role), (&line.runs, runs)];
        let columns = columns
            .into_iter()
            .filter(|(_, width)| *width > 0)
            .map(|(text, width)| format!("{text:width$}  "));
        columns.collect::<String>() + &how + "\n"
    };
    lines.iter().map(line).collect()
}

fn as_data((line, answer): (&Line, &Result<Said, String>)) -> Value {
    let (how, message) = match &line.how {
        How::Well => ("well", ""),
        How::Waits(why) => ("waits", why.as_str()),
        How::Unwell(why) => ("unwell", why.as_str()),
        How::Silent(why) => ("silent", why.as_str()),
        How::Unknown(why) => ("unknown", why.as_str()),
    };
    let said = answer.as_ref().ok();
    json!({
        "name": line.name,
        "role": Some(&line.role).filter(|role| !role.is_empty()),
        "tags": line.tags,
        "how": how,
        "message": message,
        "status": said.and_then(|said| said.status.as_ref().ok()),
        "kinds": said.map(|said| &said.kinds).filter(|kinds| !kinds.is_null()),
    })
}

/// A cluster, by what its nodes say of it.
#[derive(Default)]
struct Cluster {
    name: String,
    /// The nodes that said something.
    nodes: Vec<String>,
    /// The control planes, and how many of them answer the one that sees most of them.
    members: usize,
    up: usize,
    leader: Option<String>,
    /// Each node that isn't well, and why.
    unwell: Vec<(String, String)>,
}

/// The clusters the machines that answered are in, by name.
fn clusters<'a>(
    answers: impl Iterator<Item = (&'a String, &'a Result<Said, String>)>,
) -> Vec<Cluster> {
    let mut clusters: BTreeMap<String, Cluster> = BTreeMap::new();
    for (machine, answer) in answers {
        let Ok(said) = answer else { continue };
        let node = &said.kinds["kubernetes"];
        let Some(name) = node["cluster"].as_str() else {
            continue;
        };
        let name = short(name);
        let cluster = clusters.entry(name.clone()).or_insert_with(|| Cluster {
            name,
            ..Cluster::default()
        });
        cluster.nodes.push(machine.clone());
        let count = |field: &str| node[field].as_array().map_or(0, Vec::len);
        if count("sees") > cluster.up {
            cluster.up = count("sees");
            cluster.members = count("members");
            cluster.leader = node["leader"].as_str().map(short);
        }
        if let Some(why) = ailing(node) {
            cluster.unwell.push((machine.clone(), short(why)));
        }
    }
    clusters.into_values().collect()
}

impl Cluster {
    fn well(&self) -> bool {
        self.unwell.is_empty() && self.up > 0 && self.up == self.members && self.leader.is_some()
    }

    /// What its nodes say of it, in a line.
    fn said(&self) -> String {
        let mut said = if self.up == 0 {
            "no control plane says how it is".to_owned()
        } else {
            let leader = self.leader.as_deref().unwrap_or("none");
            let (up, members) = (self.up, self.members);
            format!("{up} of {members} control planes up, {leader} leads")
        };
        for (node, why) in &self.unwell {
            said += &format!("; {node}: {why}");
        }
        said
    }

    fn as_data(&self) -> Value {
        json!({
            "name": self.name,
            "well": self.well(),
            "message": self.said(),
            "nodes": self.nodes,
            "control_planes": self.members,
            "control_planes_up": self.up,
            "leader": self.leader,
            "unwell": self.unwell.iter().cloned().collect::<BTreeMap<_, _>>(),
        })
    }
}

impl std::fmt::Display for Cluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let well = if self.well() { "well" } else { "not well" };
        write!(f, "cluster {}: {well}, {}", self.name, self.said())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(status: Value, kinds: Value) -> Said {
        Said {
            status: Ok(status),
            kinds,
        }
    }

    #[test]
    fn a_machine_says_the_worst_that_is_wrong_with_it() {
        let how = |status, kinds| how(&said(status, kinds));
        let fine = json!({ "generation": 3, "boots_next": 3, "failed_units": [],
            "upgrade": { "kind": "done", "message": "up to date" } });
        assert_eq!(how(fine.clone(), Value::Null), How::Well);
        let node = json!({ "kubernetes": { "healthy": true, "message": "ready" },
            "release": { "message": "release 4 is good here" } });
        assert_eq!(how(fine.clone(), node), How::Well);

        let with = |field: &str, value: Value| {
            let mut status = fine.clone();
            status[field] = value;
            status
        };
        let units = with("failed_units", json!(["a.service", "b.service"]));
        let unwell = |why: &str| How::Unwell(why.into());
        assert_eq!(
            how(units, Value::Null),
            unwell("a.service, b.service failed")
        );
        let boot = json!({ "generation": 4, "runs": 3, "at": null });
        assert_eq!(
            how(with("boot_failed", boot), Value::Null),
            unwell("generation 4 didn't boot, so 3 runs")
        );
        // Someone went back to what runs, so that's settled.
        let settled = json!({ "generation": 4, "runs": 3, "at": "2026-12-24 10:00:00" });
        assert_eq!(how(with("boot_failed", settled), Value::Null), How::Well);
        let bad = json!({ "release": { "wrong": true, "message": "release 4 failed" } });
        assert_eq!(how(fine.clone(), bad), unwell("release 4 failed"));
        let node = json!({ "kubernetes": { "healthy": false, "message": "not ready" } });
        assert_eq!(how(fine.clone(), node), unwell("kubernetes: not ready"));
        let late = json!({ "etcd": { "healthy": null, "late": true, "message": "nothing heard" } });
        assert_eq!(how(fine.clone(), late), unwell("etcd: nothing heard"));
        let upgrade = |kind: &str| with("upgrade", json!({ "kind": kind, "message": "why" }));
        assert_eq!(
            how(upgrade("failed"), Value::Null),
            unwell("its last upgrade failed: why")
        );
        let waits = |why: &str| How::Waits(why.into());
        assert_eq!(how(upgrade("waiting"), Value::Null), waits("why"));
        assert_eq!(how(upgrade("held"), Value::Null), waits("held: why"));
        assert_eq!(
            how(with("boots_next", json!(4)), Value::Null),
            waits("generation 4 starts at the next boot")
        );
        assert!(matches!(
            how(with("trying", json!(true)), Value::Null),
            How::Waits(_)
        ));
        let refused = Said {
            status: Err("n1: tag:x may not `status` here".into()),
            kinds: Value::Null,
        };
        assert!(matches!(super::how(&refused), How::Unknown(_)));
    }

    #[test]
    fn a_silent_machine_is_told_from_one_that_never_joined() {
        let known = json!({ "peers": [
            { "name": "off", "path": null, "last_seen": 400 },
            { "name": "new", "path": null, "last_seen": null },
            { "name": "other", "path": "direct 10.0.0.1:7777", "last_seen": 1000 },
        ]});
        let why = |name: &str| format!("{name}: `id -u` failed: no route\n");
        let silent = |name| silent(name, Some(&known), &why(name), 1000);
        assert_eq!(silent("off"), "silent, last seen 10m ago");
        assert_eq!(silent("new"), "silent, never seen");
        assert_eq!(silent("gone"), "never joined, and SSH fails: no route");
        assert_eq!(
            silent("other"),
            "starmole reaches it, but its wrath doesn't answer: no route"
        );
        assert_eq!(
            super::silent("off", None, "no route", 0),
            "silent: no route"
        );
    }

    #[test]
    fn a_machines_toml_that_cant_be_read_is_an_error_and_without_one_starmole_says() {
        let known = json!({ "peers": [{ "name": "b" }, { "name": "a" }, { "name": "pending-1" }] });
        let dir = tempfile::tempdir().unwrap();
        let ask = || to_ask(Some(dir.path()), Ok(&known));
        let named = |name: &str, role: &str| (name.to_owned(), role.to_owned());
        assert_eq!(ask(), Ok(vec![named("a", ""), named("b", "")]));
        let write = |text: &str| std::fs::write(dir.path().join(MACHINES), text).unwrap();
        write("n2 = { role = \"node\" }\nn1 = { role = \"gpu\" }\n");
        assert_eq!(ask(), Ok(vec![named("n2", "node"), named("n1", "gpu")]));
        write("n2 = {");
        assert!(ask().is_err());
        write("n2 = { role = \"node\" }\nn1 = 3\n");
        assert!(ask().unwrap_err().contains("the entry `n1`"));
    }

    #[test]
    fn data_from_a_machine_cant_act_on_the_terminal() {
        let text = serde_json::to_string(&json!({ "a": "x\u{9b}2J\u{1b}" })).unwrap();
        let shown = harmless(&text);
        assert!(!shown.chars().any(char::is_control), "{shown}");
        assert_eq!(
            serde_json::from_str::<Value>(&shown).unwrap()["a"],
            "x\u{9b}2J\u{1b}"
        );
    }

    #[test]
    fn the_lines_are_in_columns_and_leave_out_one_nobody_has() {
        let line = |name: &str, role: &str, runs: &str, how| Line {
            name: name.into(),
            role: role.into(),
            runs: runs.into(),
            how,
            tags: Value::Null,
        };
        let lines = [
            line("n1", "node", "release 1042", How::Well),
            line("gpu-1", "gpu", "", How::Silent("never joined".into())),
        ];
        assert_eq!(
            table(&lines, false),
            "n1     node  release 1042  well\ngpu-1  gpu                 never joined\n"
        );
        let lines = [line("n1", "", "generation 3", How::Well)];
        assert_eq!(table(&lines, false), "n1  generation 3  well\n");
    }

    #[test]
    fn a_cluster_is_as_its_nodes_say() {
        let node = |healthy: bool, sees: &[&str]| {
            let kinds = json!({ "kubernetes": { "cluster": "lab", "healthy": healthy,
                "message": "not ready", "leader": "n1", "members": ["n1", "n2", "n3"],
                "sees": sees } });
            Ok(said(Value::Null, kinds))
        };
        let worker = || {
            let kinds = json!({ "kubernetes": { "cluster": "lab", "healthy": true } });
            Ok(said(Value::Null, kinds))
        };
        let say = |answers: Vec<(&str, Result<Said, String>)>| {
            let (names, answers): (Vec<String>, Vec<_>) = answers
                .into_iter()
                .map(|(name, answer)| (name.to_owned(), answer))
                .unzip();
            let clusters = clusters(names.iter().zip(&answers));
            clusters.iter().map(Cluster::to_string).collect::<Vec<_>>()
        };
        assert_eq!(
            say(vec![
                ("n1", node(true, &["n1", "n2", "n3"])),
                ("w1", worker()),
                ("off", Err("no route".into())),
            ]),
            ["cluster lab: well, 3 of 3 control planes up, n1 leads"]
        );
        // The one that sees the most knows best, and one that's gone makes it not well.
        assert_eq!(
            say(vec![
                ("n1", node(true, &["n1", "n2"])),
                ("n2", node(false, &["n2"])),
            ]),
            ["cluster lab: not well, 2 of 3 control planes up, n1 leads; n2: not ready"]
        );
        assert_eq!(
            say(vec![("w1", worker())]),
            ["cluster lab: not well, no control plane says how it is"]
        );
        let alone = Ok(said(Value::Null, json!({ "release": {} })));
        assert!(say(vec![("n1", alone)]).is_empty());
    }
}
