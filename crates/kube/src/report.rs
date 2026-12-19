//! What a node says of itself: the report the agent and the console read, in the fields every
//! kind of cluster shares, `status` for people, and `membership` for `wrath cluster`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use wrath_whole::replace;

use crate::admission::ETCD_JOINED;
use crate::cluster::{Api, Etcd, Member};
use crate::converge::{self, Options};
use crate::data::DIFFERS;
use crate::exit::Exit;
use crate::health::out_of_space;
use crate::input::Input;
use crate::paths::Layout;
use crate::reach;
use crate::record::{Membership, Part};
use crate::system::{active, failed, output, read_text, readable, systemctl};
use crate::turns::UPGRADE;

const FREE: &str = "in no cluster, and free to join one";

/// The upgrade unit that `kube upgrade` has every node start, when it has one.
const UPGRADE_UNIT: &str = "wrath-upgrade.service";

/// When this node last saw every node asked to upgrade, and when it saw that, a line each.
const ASKED: &str = "/var/lib/kubernetes/asked";

/// How a node is: `healthy`, or null while that can't be said, the reason in `message`, and the
/// other fields every kind of cluster has.
struct Report {
    healthy: Option<bool>,
    message: String,
    fields: Map<String, Value>,
}

impl Report {
    fn value(self) -> Value {
        let mut fields = self.fields;
        fields.insert("healthy".into(), json!(self.healthy));
        fields.insert("message".into(), json!(self.message));
        Value::Object(fields)
    }
}

/// Writes the report where the agent reads it, in the directory its unit has, with `EVERY`
/// seconds between reports. Before that, a node that was let in follows the control planes, and
/// answers when every node was asked to upgrade.
pub fn report(layout: &Layout, input: &Input) -> Result<String, Exit> {
    let dir = std::env::var_os("RUNTIME_DIRECTORY")
        .map(PathBuf::from)
        .ok_or("`RUNTIME_DIRECTORY` names no directory; the report's unit gives it one")?;
    let every: u64 = std::env::var("EVERY")
        .ok()
        .and_then(|every| every.parse().ok())
        .unwrap_or(0);
    // Control planes come and go, and a machine that was let in reaches those there are now.
    // This comes before what the node says of itself: a new one isn't ready yet, and the control
    // plane it came in by may go soon.
    let follow = Options {
        restart: false,
        follow: true,
    };
    if let Err(why) = converge::converge(input, &follow) {
        eprintln!("{why}");
    }
    if let Some(record) = Membership::read(&layout.record())?
        && let Err(why) = answer_asked(&record)
    {
        eprintln!("{why}");
    }
    let mut said = look(layout, input)?.value();
    if every > 0 {
        said["every"] = json!(every);
    }
    let file = dir.join("status.json");
    replace(&file, said.to_string(), 0o644).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(String::new())
}

/// This node, and from a control plane etcd's members and the cluster's nodes. With `json`, the
/// report's fields, as the agent would read them now.
pub fn status(layout: &Layout, input: &Input, json: bool) -> Result<String, Exit> {
    let report = look(layout, input)?;
    if json {
        return Ok(report.value().to_string());
    }
    let Some(record) = Membership::read(&layout.record())? else {
        return Ok(FREE.into());
    };
    let mut said = vec![format!(
        "{} at {}: {}",
        record.name, record.address, report.message
    )];
    said.extend(stopped());
    if !record.controls() {
        return Ok(said.join("\n"));
    }
    if !Path::new(ETCD_JOINED).exists() {
        said.push(
            "  it joins a cluster that another control plane has, or `wrath kube bootstrap` \
             makes one"
                .into(),
        );
        return Ok(said.join("\n"));
    }
    said.push("\netcd".into());
    match Etcd::here().within(3).members(true) {
        Ok(members) => said.extend(members.iter().map(|member| {
            let votes = if member.learner {
                "catching up"
            } else {
                "votes"
            };
            let peer = member.peers.first().map_or("", String::as_str);
            format!("  {}\t{peer}\t{votes}", named(member))
        })),
        Err(why) => said.push(format!("  doesn't answer here: {why}")),
    }
    said.push(String::new());
    match Api::admin().kubectl(&["get", "nodes", "-o", "wide"]) {
        Ok(nodes) => said.push(nodes.trim_end().to_owned()),
        Err(why) => said.push(format!("the API doesn't answer here: {why}")),
    }
    Ok(said.join("\n"))
}

/// Which cluster this machine is in, as what, and where to reach it, for `wrath cluster`. One
/// that's in none says which part it can have.
pub fn membership(layout: &Layout, input: &Input) -> Result<String, String> {
    let Some(record) = Membership::read(&layout.record())? else {
        return Ok(json!({ "cluster": null, "part": Part::of(input) }).to_string());
    };
    let server = if input.endpoint.is_empty() {
        &record.address
    } else {
        &input.endpoint
    };
    let server = if server.contains(':') {
        format!("https://{server}")
    } else {
        format!("https://{server}:6443")
    };
    let said = json!({
        "cluster": record.cluster,
        "name": record.name,
        "part": record.part,
        "control_planes": record.control_planes,
        "server": server,
        "ca": record.ca,
    });
    Ok(said.to_string())
}

/// The report as things are now.
fn look(layout: &Layout, input: &Input) -> Result<Report, String> {
    let mut fields = Map::new();
    fields.insert("kind".into(), json!("kubernetes"));
    let Some(record) = Membership::read(&layout.record())? else {
        fields.insert("part".into(), json!(Part::of(input)));
        return Ok(Report {
            healthy: None,
            message: FREE.into(),
            fields,
        });
    };
    fields.insert("cluster".into(), json!(record.cluster));
    fields.insert("part".into(), json!(record.part));
    fields.insert("name".into(), json!(record.name));
    fields.insert("version".into(), json!(input.version));
    fields.insert("votes".into(), json!(false));
    if !record.by.is_empty() {
        fields.insert("by".into(), json!(record.by));
        fields.insert("at".into(), json!(record.at));
    }
    let actions: &[&str] = if record.controls() {
        &["leave", "snapshot"]
    } else {
        &["leave"]
    };
    fields.insert("actions".into(), json!(actions));
    let (healthy, message) = how(&record, &mut fields);
    Ok(Report {
        healthy,
        message,
        fields,
    })
}

/// Whether the node is well, and why, with what etcd says in `fields` on a control plane.
fn how(record: &Membership, fields: &mut Map<String, Value>) -> (Option<bool>, String) {
    let etcd = if record.controls() {
        match control_planes(record, fields) {
            Ok(up) => up,
            Err(said) => return said,
        }
    } else {
        String::new()
    };
    if !active("kubelet.service") {
        return (Some(false), format!("the kubelet isn't running{etcd}"));
    }
    let api = Api::node();
    let node = match api.json(&["get", "node", &record.name]) {
        Ok(node) => node,
        Err(why) => {
            let said = format!("can't ask the API about this node{etcd}: {why}");
            return (Some(false), said);
        }
    };
    if let Some(why) = not_ready(&node) {
        return (Some(false), format!("not ready: {why}{etcd}"));
    }
    if failed("kubernetes-upgraded.service") {
        let said = format!(
            "ready{etcd}, but not with the system it was upgraded to, so it keeps \
             its turn"
        );
        return (Some(false), said);
    }
    if record.controls() && failed("kubernetes-snapshot.service") {
        let said = format!("ready{etcd}, but saving the cluster's state failed");
        return (Some(false), said);
    }
    if let Some(silent) = reach::unanswered(&api, &record.name, &node)
        && !silent.is_empty()
    {
        return (
            Some(false),
            format!("ready{etcd}, but {}", reach::said(&silent)),
        );
    }
    (Some(true), format!("ready{etcd}"))
}

/// How many control planes are up, said as the end of the message, or what's wrong with etcd
/// here. Its members, who leads and which answer go into `fields`.
fn control_planes(
    record: &Membership,
    fields: &mut Map<String, Value>,
) -> Result<String, (Option<bool>, String)> {
    if !Path::new(ETCD_JOINED).exists() {
        return Err((None, "in no cluster yet".into()));
    }
    if Path::new(DIFFERS).exists() {
        let said = "etcd here had other data than the rest, so it's stopped; it needs theirs";
        return Err((Some(false), said.into()));
    }
    let here = Etcd::here().within(3);
    let members = match here.members(true) {
        Ok(members) => members,
        Err(why) if why.contains("learner") => {
            return Err((None, "catching up with the other control planes".into()));
        }
        Err(_) => return Err((Some(false), "etcd doesn't answer here".into())),
    };
    if !out_of_space(&here, &members).is_empty() {
        let said = "etcd is out of space, so nothing in the cluster can change";
        return Err((Some(false), said.into()));
    }
    if failed("kubernetes-compare.service") {
        let said = "control planes' etcds have different data, and no half agrees";
        return Err((Some(false), said.into()));
    }
    // Each is asked by itself, so one that doesn't answer keeps the others' answers.
    let answers: BTreeMap<u64, Value> = members
        .iter()
        .filter_map(|member| {
            let url = member.clients.first()?;
            let said = Etcd::at(url).within(1).json(&["endpoint", "status"]).ok()?;
            Some((member.id, said[0]["Status"].clone()))
        })
        .collect();
    let view = View::of(&record.name, &members, &answers);
    let up = format!(", {} of {} control planes up", view.up, view.voters);
    let enough = view.up > view.voters / 2 && view.leader.is_some();
    fields.extend(view.fields());
    if !enough {
        return Err((
            Some(false),
            format!("too few control planes answer here{up}"),
        ));
    }
    Ok(up)
}

/// What one control plane sees of etcd's members.
#[derive(Debug, PartialEq)]
struct View {
    votes: bool,
    leader: Option<String>,
    members: Vec<String>,
    sees: Vec<String>,
    /// How many members vote, and how many of those answer.
    voters: usize,
    up: usize,
    /// The space its data takes, in KB.
    size: u64,
}

impl View {
    /// What `name` sees, from the `members` etcd lists and the `answers` each gave, by its ID.
    fn of(name: &str, members: &[Member], answers: &BTreeMap<u64, Value>) -> Self {
        let by_id = |id: u64| members.iter().find(|m| m.id == id).map(named);
        let me = members.iter().find(|member| member.name == name);
        let mine = me.and_then(|me| answers.get(&me.id));
        let mut all: Vec<String> = members.iter().map(named).collect();
        all.sort();
        let mut sees: Vec<String> = answers.keys().filter_map(|id| by_id(*id)).collect();
        sees.sort();
        let voting = members.iter().filter(|member| !member.learner);
        Self {
            votes: me.is_some_and(|me| !me.learner),
            leader: mine
                .and_then(|mine| mine["leader"].as_u64())
                .filter(|id| *id != 0)
                .and_then(by_id),
            members: all,
            sees,
            voters: voting.clone().count(),
            up: voting.filter(|m| answers.contains_key(&m.id)).count(),
            size: mine
                .and_then(|mine| mine["dbSizeInUse"].as_u64())
                .unwrap_or(0)
                / 1024,
        }
    }

    fn fields(self) -> Map<String, Value> {
        let fields = json!({
            "votes": self.votes,
            "leader": self.leader,
            "members": self.members,
            "sees": self.sees,
            "details": { "database size": format!("{} KB", self.size) },
        });
        match fields {
            Value::Object(fields) => fields,
            _ => unreachable!("it's an object"),
        }
    }
}

fn named(member: &Member) -> String {
    if member.name.is_empty() {
        "not started".into()
    } else {
        member.name.clone()
    }
}

/// Why the node isn't ready, when it says it isn't.
fn not_ready(node: &Value) -> Option<String> {
    let conditions = node["status"]["conditions"].as_array()?;
    let ready = conditions.iter().find(|c| c["type"] == "Ready")?;
    (ready["status"] != "True").then(|| ready["message"].as_str().unwrap_or("").to_owned())
}

/// The node's parts that should run and don't, or that failed, a line each.
fn stopped() -> Vec<String> {
    // These run now and then, or once.
    const NOW_AND_THEN: &[&str] = &[
        "kubernetes.service",
        "kubernetes-compare.service",
        "kubernetes-renew.service",
        "kubernetes-report.service",
        "kubernetes-snapshot.service",
        "kubernetes-upgraded.service",
    ];
    let listed = output(
        "systemctl",
        &[
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            "--output=json",
            "kube*.service",
            "etcd.service",
            "containerd.service",
            "flanneld.service",
        ],
    )
    .unwrap_or_default();
    let units: Vec<Value> = serde_json::from_str(&listed).unwrap_or_default();
    units
        .iter()
        .filter(|unit| unit["active"] != "active")
        .filter(|unit| {
            let name = unit["unit"].as_str().unwrap_or_default();
            unit["active"] == "failed" || !NOW_AND_THEN.contains(&name)
        })
        .map(|unit| {
            let (name, active, sub) = (&unit["unit"], &unit["active"], &unit["sub"]);
            let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            format!("  {} is {} ({})", text(name), text(active), text(sub))
        })
        .collect()
}

/// `kube upgrade` writes in the cluster when it asked every node to upgrade. Each starts what its
/// timer would, and notes on itself how that went, with when it was asked as its name: nodes'
/// clocks aren't the same.
fn answer_asked(record: &Membership) -> Result<(), String> {
    let api = Api::node();
    let upgrades = api.within(
        10,
        &[
            "-n",
            "kube-system",
            "get",
            "configmap",
            UPGRADE,
            "-o",
            "json",
        ],
    );
    let Ok(upgrades) = upgrades else {
        return Ok(());
    };
    let upgrades: Value = serde_json::from_str(&upgrades).unwrap_or_default();
    let Some(asked) = upgrades["data"]["asked"].as_str().filter(|a| !a.is_empty()) else {
        return Ok(());
    };
    let has_unit = Path::new("/etc/systemd/system").join(UPGRADE_UNIT).exists();
    let seen = read_text(Path::new(ASKED)).unwrap_or_default();
    let mut seen: Vec<String> = seen.lines().map(str::to_owned).collect();
    // One that runs already may have an older configuration, so it's asked again after that.
    let starting = output("systemctl", &["show", "-P", "SubState", UPGRADE_UNIT])
        .is_ok_and(|state| state.trim() == "start");
    if seen.first().map(String::as_str) != Some(asked) && has_unit && !starting {
        seen = vec![asked.to_owned(), readable(true)];
        let path = Path::new(ASKED);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        replace(path, format!("{}\n", seen.join("\n")), 0o644)
            .map_err(|e| format!("{ASKED}: {e}"))?;
        systemctl("start", &["--no-block", UPGRADE_UNIT])?;
    }
    let mut note = if !has_unit {
        json!({ "kind": "failed", "message": "it has no `updates.automatic`" })
    } else if seen.first().map(String::as_str) == Some(asked) {
        let since = seen.get(1).cloned().unwrap_or_default();
        let ended = read_text(Path::new("/wrath/system/upgrade.json")).unwrap_or_default();
        outcome(&ended, &since)
    } else {
        json!({ "kind": "running" })
    };
    note["asked"] = json!(asked);
    let node = api.json(&["get", "node", &record.name])?;
    let noted = node["metadata"]["annotations"]["wrath.build/upgrade"].as_str();
    let note = note.to_string();
    if noted != Some(note.as_str()) {
        let annotation = format!("wrath.build/upgrade={note}");
        let args = ["annotate", "--overwrite", "node", &record.name, &annotation];
        api.within(10, &args)?;
    }
    Ok(())
}

/// How the last upgrade went, from what it wrote in `ended`, if it ended `since` this node was
/// asked; running if not.
fn outcome(ended: &str, since: &str) -> Value {
    let ended: Value = serde_json::from_str(ended).unwrap_or_default();
    match ended["at"].as_str() {
        Some(at) if at >= since => json!({ "kind": ended["kind"], "message": ended["message"] }),
        _ => json!({ "kind": "running" }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn members() -> Vec<Member> {
        serde_json::from_value(json!([
            {"ID": 1, "name": "cp1", "clientURLs": ["https://10.0.0.1:2379"]},
            {"ID": 2, "name": "cp2", "clientURLs": ["https://10.0.0.2:2379"]},
            {"ID": 3, "name": "cp3", "clientURLs": ["https://10.0.0.3:2379"]},
            {"ID": 4, "name": "", "isLearner": true},
        ]))
        .unwrap()
    }

    #[test]
    fn a_control_plane_sees_who_leads_and_who_answers() {
        let answers = BTreeMap::from([
            (1, json!({"leader": 2, "dbSizeInUse": 2_097_152})),
            (2, json!({"leader": 2, "dbSizeInUse": 2_097_152})),
        ]);
        let view = View::of("cp1", &members(), &answers);
        assert_eq!(
            view,
            View {
                votes: true,
                leader: Some("cp2".into()),
                members: vec![
                    "cp1".into(),
                    "cp2".into(),
                    "cp3".into(),
                    "not started".into()
                ],
                sees: vec!["cp1".into(), "cp2".into()],
                voters: 3,
                up: 2,
                size: 2048,
            }
        );
        let fields = view.fields();
        assert_eq!(fields["details"]["database size"], "2048 KB");
    }

    #[test]
    fn one_cut_off_sees_only_itself_and_no_leader() {
        let answers = BTreeMap::from([(3, json!({"leader": 0, "dbSizeInUse": 1024}))]);
        let view = View::of("cp3", &members(), &answers);
        assert_eq!((view.leader, view.up, view.voters), (None, 1, 3));
        assert_eq!(view.sees, vec!["cp3".to_owned()]);
    }

    #[test]
    fn a_node_is_ready_unless_it_says_otherwise() {
        let node = |status: &str| {
            json!({"status": {"conditions": [
                {"type": "MemoryPressure", "status": "False"},
                {"type": "Ready", "status": status, "message": "Kubelet stopped posting"},
            ]}})
        };
        assert_eq!(not_ready(&node("True")), None);
        assert_eq!(
            not_ready(&node("Unknown")).as_deref(),
            Some("Kubelet stopped posting")
        );
        assert_eq!(not_ready(&json!({})), None);
    }

    #[test]
    fn an_upgrade_counts_only_when_it_ended_after_the_node_was_asked() {
        let ended = r#"{"at": "2026-12-15 10:00:05", "kind": "done", "message": "switched"}"#;
        let done = json!({"kind": "done", "message": "switched"});
        assert_eq!(outcome(ended, "2026-12-15 10:00:00"), done);
        assert_eq!(
            outcome(ended, "2026-12-15 11:00:00"),
            json!({"kind": "running"})
        );
        assert_eq!(
            outcome("", "2026-12-15 10:00:00"),
            json!({"kind": "running"})
        );
    }

    #[test]
    fn membership_says_where_to_reach_the_cluster() {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::under(root.path());
        let mut input: Input = serde_json::from_value(json!({
            "verb": "membership", "cluster": "", "control_plane": true,
        }))
        .unwrap();
        let none: Value = serde_json::from_str(&membership(&layout, &input).unwrap()).unwrap();
        assert_eq!(none, json!({"cluster": null, "part": "control-plane"}));
        input.cluster = "prod".into();
        let record = Membership::from_configuration(&input, "cp1", "10.0.0.1", "CA");
        record.write(&layout.record()).unwrap();
        let said: Value = serde_json::from_str(&membership(&layout, &input).unwrap()).unwrap();
        assert_eq!(said["server"], "https://10.0.0.1:6443");
        assert_eq!(said["part"], "control-plane");
        input.endpoint = "api.example:443".into();
        let said: Value = serde_json::from_str(&membership(&layout, &input).unwrap()).unwrap();
        assert_eq!(said["server"], "https://api.example:443");
    }
}
