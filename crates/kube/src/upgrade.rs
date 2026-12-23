//! Nodes upgrade themselves and take turns at it, under guards. `before` has a say before a switch
//! that restarts the node's parts or the machine: control planes go one at a time, and workers as
//! many at once as `upgrades.workers` says. `after` gives the turn up once the node is well again.
//! `upgrade` asks every node to look for a new system now, and shows how they get on. `hold` and
//! `release` keep nodes from taking a turn, and let them again.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::admission::ETCD_JOINED;
use crate::cluster::{Api, Etcd};
use crate::data::snapshot;
use crate::exit::Exit;
use crate::input::{Input, Limits};
use crate::leaving::others_in;
use crate::paths::Layout;
use crate::record::Membership;
use crate::system::{
    active, caller, minor, output, read_text, readable, retry, systemctl, unix_now,
};
use crate::turns::{Changed, Hold, Turn, Turns, UPGRADE, change};

/// How a node reaches its cluster for its turn.
struct Node {
    record: Membership,
    api: Api,
    etcd: Etcd,
    others: String,
}

impl Node {
    /// This node, if it's in a cluster whose API it can reach. A control plane asks its own API
    /// server, and a worker asks as the node it is.
    fn here(layout: &Layout) -> Result<Option<Self>, String> {
        let Some(record) = Membership::read(&layout.record())? else {
            return Ok(None);
        };
        let (ready, api, others) = if record.controls() {
            (
                Path::new(ETCD_JOINED).exists(),
                Api::admin(),
                others_in(&record),
            )
        } else {
            (
                layout.kubelet_kubeconfig().exists(),
                Api::node(),
                String::new(),
            )
        };
        if !ready {
            return Ok(None);
        }
        Ok(Some(Self {
            record,
            api,
            etcd: Etcd::here(),
            others,
        }))
    }

    fn name(&self) -> &str {
        &self.record.name
    }

    /// What's broken on a control plane may be what the upgrade repairs, so without its own API
    /// and etcd it asks those of another.
    fn reach_others(&mut self) {
        if self.others.is_empty() {
            return;
        }
        if self.api.kubectl(&["get", "--raw", "/readyz"]).is_err() {
            for url in self.others.split(',') {
                let api = self.api.on(&api_at(url));
                if api.kubectl(&["get", "--raw", "/readyz"]).is_ok() {
                    self.api = api;
                    break;
                }
            }
        }
        if !self.etcd.healthy() {
            self.etcd = Etcd::at(&self.others);
        }
    }
}

/// The API server on the machine whose etcd is at `url`.
fn api_at(url: &str) -> String {
    let host = url.rsplit_once(':').map_or(url, |(host, _)| host);
    format!("{host}:6443")
}

/// What `before` found of the cluster, and whether the versions go with the new one here.
struct Look {
    nodes: Value,
    node: Value,
    new: u32,
    now: u32,
    /// What to save the cluster's state as first, if this is the node to do that.
    before: Option<String>,
}

/// Looks at the cluster's nodes. None when this one isn't among them, so it has nothing in the
/// cluster to disrupt.
fn look(node: &Node, system: &Path) -> Result<Option<Look>, Exit> {
    let nodes = node
        .api
        .json(&["get", "nodes"])
        .map_err(|_| wait("the cluster's API doesn't answer"))?;
    let items = nodes["items"].as_array().map_or(&[][..], Vec::as_slice);
    let Some(this) = items
        .iter()
        .find(|n| n["metadata"]["name"] == node.name())
        .cloned()
    else {
        return Ok(None);
    };
    let version_of = |program: &Path| {
        output(&program.to_string_lossy(), &["--version"])
            .ok()
            .and_then(|v| minor(&v))
    };
    let new = version_of(&system.join("bin/kubelet")).ok_or("the new system has no kubelet")?;
    let now = minor(
        this["status"]["nodeInfo"]["kubeletVersion"]
            .as_str()
            .unwrap_or_default(),
    )
    .unwrap_or(new);
    let mut planes: Vec<u32> = items
        .iter()
        .filter(|n| {
            n["metadata"]["labels"]
                .get("node-role.kubernetes.io/control-plane")
                .is_some()
        })
        .filter_map(|n| minor(n["status"]["nodeInfo"]["kubeletVersion"].as_str()?))
        .collect();
    planes.sort_unstable();
    let oldest = planes.first().copied().unwrap_or(0);
    let mut before = None;
    if node.record.controls() {
        if new < now {
            return Err(refuse(format!(
                "the cluster runs Kubernetes 1.{now}, which can't go back to 1.{new}"
            )));
        }
        // One that's at the version already, such as after a try that failed, has nothing to skip.
        if new != now && new > oldest + 1 {
            return Err(refuse(format!(
                "Kubernetes goes up one minor version at a time, and a control plane still runs \
                 1.{oldest}: go to 1.{} before 1.{new}",
                oldest + 1
            )));
        }
        // The API server can be a minor version ahead of the one it acts as, which the kubelet
        // has. It can go back as long as no control plane acts as the newer one.
        let new_api = version_of(&system.join("bin/kube-apiserver"));
        let now_api = version_of(Path::new("/run/system/bin/kube-apiserver"));
        if let Some(new_api) = new_api.filter(|new_api| Some(*new_api) != now_api) {
            // What this one acts as, its kubelet is too, also when the cluster doesn't have that.
            let mut apis: Vec<u32> = now_api.into_iter().collect();
            let mut acting = planes.clone();
            acting.extend(version_of(Path::new("/run/system/bin/kubelet")));
            for url in node.others.split(',').filter(|url| !url.is_empty()) {
                let server = api_at(url);
                let said = node.api.on(&server).kubectl(&["get", "--raw", "/version"]);
                let Some(version) = said
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                else {
                    // It's at least what its kubelet is, so this can be enough to know.
                    if new_api > oldest + 1 {
                        return Err(wait(format!("the API doesn't answer at {server}")));
                    }
                    continue;
                };
                apis.extend(version["gitVersion"].as_str().and_then(minor));
                let emulated = &version["emulationMinor"];
                acting.extend(
                    emulated
                        .as_str()
                        .and_then(|m| m.parse().ok())
                        .or(emulated.as_u64().map(|m| m as u32)),
                );
            }
            let oldest_api = apis.iter().min().copied().unwrap_or(new_api);
            if new_api > oldest_api + 1 {
                return Err(refuse(format!(
                    "a control plane still runs Kubernetes 1.{oldest_api}: go to 1.{} before \
                     1.{new_api}",
                    oldest_api + 1
                )));
            }
            let newest = acting.iter().max().copied().unwrap_or(0);
            if Some(new_api) <= now_api && new_api < newest {
                return Err(refuse(format!(
                    "a control plane acts as Kubernetes 1.{newest} already, so the cluster can't \
                     go back to 1.{new_api}"
                )));
            }
            // The first control plane to run a newer version, or below to act as one, saves what
            // there was before.
            if apis.iter().max().is_none_or(|newest| *newest < new_api) {
                before = Some(format!("before-1.{new_api}"));
            }
        }
        if before.is_none() && planes.last().is_none_or(|newest| *newest < new) {
            before = Some(format!("before-acting-as-1.{new}"));
        }
    } else if new > oldest && !planes.is_empty() {
        return Err(wait(format!(
            "control planes go first, and one still runs Kubernetes 1.{oldest}"
        )));
    }
    Ok(Some(Look {
        nodes,
        node: this,
        new,
        now,
        before,
    }))
}

/// Why this node can't take a turn now, if it can't: which others have theirs, and whether they
/// got through.
fn waits(turns: &Turns, name: &str, alone: bool, limits: &Limits, now: i64) -> Option<String> {
    let others: Vec<(String, Turn)> = turns.all().into_iter().filter(|(n, _)| n != name).collect();
    let failed: Vec<&str> = others
        .iter()
        .filter(|(_, t)| t.failed_by(now))
        .map(|(n, _)| n.as_str())
        .collect();
    let (first, turn) = others.iter().find(|(_, t)| t.alone).or(others.first())?;
    let first = format!("{first} is upgrading, since {}", turn.since);
    if alone || others.iter().any(|(_, t)| t.alone) {
        Some(first)
    } else if failed.len() > limits.failed as usize {
        Some(format!(
            "{} didn't get through an upgrade",
            failed.join(", ")
        ))
    } else if others.len() < limits.workers as usize {
        None
    } else if others.len() == 1 {
        Some(first)
    } else {
        Some(format!(
            "{} workers are upgrading, and no more go at once",
            others.len()
        ))
    }
}

/// What holds `name` back, said as people read it.
pub fn held(name: &str, hold: &Hold) -> String {
    let why = if hold.why.is_empty() {
        String::new()
    } else {
        format!(": {}", hold.why)
    };
    format!(
        "{} holds {name} back from upgrading, since {}{why}",
        hold.by, hold.since
    )
}

fn wait(why: impl Into<String>) -> Exit {
    Exit::wait(why)
}

fn refuse(why: impl Into<String>) -> Exit {
    Exit::refuse(why)
}

/// Changes the turn `name` has, or ends with `failed` when the cluster doesn't take the change.
fn change_mine(
    api: &Api,
    name: &str,
    with: impl Fn(Turn) -> Option<Turn>,
    failed: Exit,
) -> Result<(), Exit> {
    match change(api, name, with) {
        Ok(Changed::Done) => Ok(()),
        Ok(Changed::NoTurn) => Err(refuse("someone took this node's turn")),
        Err(_) => Err(failed),
    }
}

/// Runs `undo` when dropped, unless `done` was called first.
struct OnFailure<F: FnMut()> {
    undo: Option<F>,
}

impl<F: FnMut()> OnFailure<F> {
    fn new(undo: F) -> Self {
        Self { undo: Some(undo) }
    }

    fn done(&mut self) {
        self.undo = None;
    }
}

impl<F: FnMut()> Drop for OnFailure<F> {
    fn drop(&mut self) {
        if let Some(mut undo) = self.undo.take() {
            undo();
        }
    }
}

/// Asks the checks in `updates.checks`, by the command `system` has for them, if it has any.
fn checks(system: &Path) -> Result<(), Exit> {
    let file = system.join("etc/wrath/commands.json");
    let listed: Value =
        serde_json::from_str(&read_text(&file)?).map_err(|e| format!("{}: {e}", file.display()))?;
    let Some(command) = listed.get("updates check") else {
        return Ok(());
    };
    let field = |name: &str| command[name].as_str().unwrap_or_default();
    let ran = Command::new(system.join(field("run")))
        .env("PATH", field("path"))
        .env("WRATH_INPUT", system.join(field("input")))
        .env("WRATH_SYSTEM", system)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot run `wrath updates check`: {e}"))?;
    let said = String::from_utf8_lossy(&ran.stdout);
    let last = said.lines().rfind(|line| !line.trim().is_empty());
    let why = last.unwrap_or("`wrath updates check` failed").to_owned();
    match ran.status.code() {
        Some(0) => Ok(()),
        Some(75) => Err(wait(why)),
        _ => Err(refuse(why)),
    }
}

/// Has a say before a switch to the system in `WRATH_SYSTEM`. Once this node has its turn, pods
/// are moved off it if they can't stay.
pub fn before(layout: &Layout, input: &Input) -> Result<(), Exit> {
    let system = std::env::var("WRATH_SYSTEM").map_err(|_| "`WRATH_SYSTEM` isn't set")?;
    let system = Path::new(&system);
    let reboot = std::env::var("WRATH_REBOOT").is_ok_and(|reboot| !reboot.is_empty());
    // In no cluster, only a reboot disrupts anything.
    let outside = || if reboot { checks(system) } else { Ok(()) };
    let Some(mut node) = Node::here(layout)? else {
        return outside();
    };
    node.reach_others();
    if look(&node, system)?.is_none() {
        return outside();
    }
    if node.record.controls() && !node.others.is_empty() {
        // Without this one, every other that has a vote has to be there.
        let members = node
            .etcd
            .members(false)
            .map_err(|_| wait("etcd doesn't answer here"))?;
        for member in members.iter().filter(|m| m.name != node.name()) {
            let Some(url) = member.clients.first().filter(|_| !member.learner) else {
                return Err(wait("another control plane is still joining"));
            };
            if !Etcd::at(url).healthy() {
                return Err(wait(format!("etcd isn't healthy at {url}")));
            }
        }
    }

    let name = node.name().to_owned();
    let api = &node.api;
    // A control plane goes alone, also as it becomes one or is one no more.
    let alone = input.control_plane || node.record.controls();
    // A cluster from before there were turns has nowhere to keep one.
    if node.record.controls() && Turns::read(api).is_err() {
        let _ = api.kubectl(&["-n", "kube-system", "create", "configmap", UPGRADE]);
    }
    let mut turns =
        Turns::read(api).map_err(|_| wait("the cluster doesn't say whose turn it is yet"))?;
    let mut undo_turn = OnFailure::new(|| {
        if let Err(why) = after(layout, Mode::Undo) {
            eprintln!("{}", why.message);
        }
    });
    let mut restart_later = OnFailure::new(|| {
        let _ = systemctl("start", &["--no-block", "kubernetes-upgraded.service"]);
    });
    if turns.of(&name).is_none() {
        restart_later.done();
        if let Some(hold) = turns.hold_on(&name) {
            undo_turn.done();
            return Err(wait(held(&name, &hold)));
        }
        let mut tries = 0;
        loop {
            if let Some(why) = waits(&turns, &name, alone, &input.upgrades, unix_now()) {
                undo_turn.done();
                return Err(wait(why));
            }
            // From here, anything but going on gives the turn back. That includes a try that
            // seemed to fail, as its answer may have been lost. It may still wait to give up a
            // turn someone took, and would give up this one.
            let _ = systemctl("stop", &["kubernetes-upgraded.service"]);
            let turn = Turn {
                since: readable(false),
                at: unix_now(),
                alone,
                ..Turn::default()
            };
            turns.set(&name, &turn);
            if turns.write(api).is_ok() {
                break;
            }
            tries += 1;
            if tries == 5 {
                return Err(wait("other nodes took their turns first"));
            }
            std::thread::sleep(Duration::from_secs(1));
            turns = Turns::read(api).map_err(|_| wait("the cluster's API doesn't answer"))?;
        }
    } else {
        // It has its turn from an upgrade that didn't work out, and this one comes after it. If
        // this one doesn't go on either, the node only gives up the turn once it's well. If it
        // failed, it counts as failed until then.
        undo_turn.done();
        let _ = systemctl("stop", &["kubernetes-upgraded.service"]);
        let now = unix_now();
        let retried = |turn: Turn| {
            Some(Turn {
                system: String::new(),
                failed: turn.failed_by(now),
                at: now,
                ..turn
            })
        };
        change_mine(
            api,
            &name,
            retried,
            wait("this node's turn can't be changed now"),
        )?;
    }
    // A control plane may have upgraded between the first look and the turn. None can now.
    let Some(look) = look(&node, system)? else {
        return outside();
    };
    // From here on the node is disrupted. One that waits gives its turn back.
    checks(system)?;
    if let Some(name) = &look.before {
        eprintln!("saving the cluster's state as {name}");
        snapshot(layout, Some(name.clone()), None)
            .map_err(|_| refuse("saving the cluster's state failed"))?;
    }
    // Pods go on while the node's programs restart, but not through a reboot, nor may a kubelet
    // find pods of an older minor version. With no other node to go to, they stay and come back
    // with it.
    if elsewhere(&look.nodes, &name) > 0 && (reboot || look.new != look.now) {
        move_pods(api, &name, &look.node)?;
    }
    // What it has to come back with. Without this, it never went on.
    let system = std::fs::canonicalize(system).unwrap_or(system.to_owned());
    let system = system.to_string_lossy().into_owned();
    let with_system = |turn| {
        Some(Turn {
            system: system.clone(),
            ..turn
        })
    };
    change_mine(api, &name, with_system, refuse("keeping the turn failed"))?;
    undo_turn.done();
    restart_later.done();
    Ok(())
}

/// How many other nodes could take pods: ready, schedulable and without a taint that keeps them
/// off.
fn elsewhere(nodes: &Value, name: &str) -> usize {
    let items = nodes["items"].as_array().into_iter().flatten();
    items
        .filter(|n| n["metadata"]["name"] != name && n["spec"]["unschedulable"] != true)
        .filter(|n| ready(n))
        .filter(|n| {
            let mut taints = n["spec"]["taints"].as_array().into_iter().flatten();
            !taints.any(|t| t["effect"] == "NoSchedule")
        })
        .count()
}

fn ready(node: &Value) -> bool {
    let mut conditions = node["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten();
    conditions.any(|c| c["type"] == "Ready" && c["status"] == "True")
}

/// Cordons the node, saying so in its turn, and evicts the pods a controller makes again
/// elsewhere. Those a DaemonSet or the node itself has stay, as do those nothing would make again.
fn move_pods(api: &Api, name: &str, node: &Value) -> Result<(), Exit> {
    if node["spec"]["unschedulable"] != true {
        let cordoned = |turn| {
            Some(Turn {
                cordoned: true,
                ..turn
            })
        };
        change_mine(
            api,
            name,
            cordoned,
            refuse("saying that the node is cordoned failed"),
        )?;
        api.kubectl(&["cordon", name])
            .map_err(|_| refuse("keeping new pods off this node failed"))?;
    }
    eprintln!("moving pods off {name}");
    let ends = Instant::now() + Duration::from_secs(1800);
    let mut said = String::new();
    loop {
        let selector = format!("--field-selector=spec.nodeName={name}");
        let pods = api
            .json(&["get", "pods", "-A", &selector])
            .map_err(|_| refuse("asking for this node's pods failed"))?;
        let moving: Vec<(&str, &str, bool)> = pods["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| !matches!(p["status"]["phase"].as_str(), Some("Succeeded" | "Failed")))
            .filter(|p| {
                let mut owners = p["metadata"]["ownerReferences"]
                    .as_array()
                    .into_iter()
                    .flatten();
                owners.any(|o| {
                    o["controller"] == true
                        && !matches!(o["kind"].as_str(), Some("DaemonSet" | "Node"))
                })
            })
            .filter_map(|p| {
                let meta = &p["metadata"];
                let leaving = meta.get("deletionTimestamp").is_some_and(|t| !t.is_null());
                Some((meta["namespace"].as_str()?, meta["name"].as_str()?, leaving))
            })
            .collect();
        let Some(&(first_namespace, first_name, _)) = moving.first() else {
            return Ok(());
        };
        let mut stays = String::new();
        for &(namespace, pod, leaving) in &moving {
            if leaving {
                continue;
            }
            let eviction = serde_json::json!({
                "apiVersion": "policy/v1",
                "kind": "Eviction",
                "metadata": { "namespace": namespace, "name": pod },
            });
            let at = format!("/api/v1/namespaces/{namespace}/pods/{pod}/eviction");
            if api.create(&eviction, &["--raw", &at]).is_err() {
                stays = format!("{namespace}/{pod}");
            }
        }
        if !stays.is_empty() && stays != said {
            eprintln!("{stays} can't move yet, as its disruption budget has it");
            said = stays.clone();
        }
        if Instant::now() > ends {
            let last = if stays.is_empty() {
                format!("{first_namespace}/{first_name}")
            } else {
                stays
            };
            return Err(refuse(format!(
                "pods didn't move off this node in 30 minutes; the last was {last}"
            )));
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// When `after` runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// After a switch, as the guard runs it.
    Switched,
    /// When the machine starts, waiting for as long as it takes.
    Boot,
    /// The upgrade didn't go on, so there's nothing to wait for.
    Undo,
}

/// Once this node is past an upgrade and well again, lets pods back on it and gives up its turn,
/// so the next node can go. A node that isn't keeps its turn and says there that it failed, which
/// stops the others, unless more may fail.
pub fn after(layout: &Layout, mode: Mode) -> Result<(), Exit> {
    let Some(node) = Node::here(layout)? else {
        return Ok(());
    };
    let (api, name) = (&node.api, node.name());
    // However this ends without giving up the turn, the unit goes on trying.
    let mut try_again = OnFailure::new(|| {
        if mode != Mode::Boot {
            let _ = systemctl("start", &["--no-block", "kubernetes-upgraded.service"]);
        }
    });
    let patience = if mode == Mode::Undo { 60 } else { 900 };
    let mut ends = uptime() + patience;
    let mut failed = false;
    // Says in the cluster that this node didn't get through, once.
    let mut fails = || {
        if !failed {
            failed = change(api, name, |turn| {
                Some(Turn {
                    failed: true,
                    ..turn
                })
            })
            .is_ok();
        }
        failed
    };
    let mut turns = loop {
        match Turns::read(api) {
            Ok(turns) => break turns,
            Err(_) if mode != Mode::Boot && uptime() >= ends => {
                return Err(Exit::said(1, "the API doesn't answer"));
            }
            Err(_) => std::thread::sleep(Duration::from_secs(5)),
        }
    };
    let Some(mine) = turns.of(name) else {
        try_again.done();
        return Ok(());
    };
    if mode == Mode::Boot && !mine.system.is_empty() {
        let running = std::fs::canonicalize("/run/system").unwrap_or_default();
        if Path::new(&mine.system) != running {
            // One that's a generation here, or that `wrath try` switched to, ran, and something
            // is wrong with it. Any other was never switched to, such as when the power went just
            // before.
            if ran_here(&mine.system) {
                eprintln!(
                    "this node came back from an upgrade with another system than the upgrade's, \
                     so it keeps its turn and the other nodes wait"
                );
                // With anything but 3, its unit tries again.
                return Err(Exit::said(if fails() { 3 } else { 1 }, ""));
            }
            eprintln!(
                "the upgrade ended before this node switched to its system, so the next one can go"
            );
        }
    }
    // The API may have been away for long, and this node can't be well without it.
    if mode == Mode::Boot {
        ends = uptime() + patience;
    }
    let mut said = String::new();
    while mode != Mode::Undo
        && let Err(why) = well(&node)
    {
        if why != said {
            eprintln!("waiting: {why}");
            said = why.clone();
        }
        if uptime() >= ends {
            fails();
            if mode != Mode::Boot {
                return Err(Exit::said(
                    1,
                    format!("{why}, 15 minutes after the upgrade, so it keeps its turn"),
                ));
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    turns = Turns::read(api)?;
    let Some(mine) = turns.of(name) else {
        try_again.done();
        return Ok(());
    };
    // Someone else may have cordoned it before, and has a reason to.
    if mine.cordoned {
        api.kubectl(&["uncordon", name])?;
    }
    if change(api, name, |_| None).is_err() {
        return Err(Exit::said(1, "giving up this node's turn failed"));
    }
    // What failed for an upgrade before is over too.
    if mode != Mode::Boot {
        let _ = systemctl("reset-failed", &["kubernetes-upgraded.service"]);
    }
    try_again.done();
    Ok(())
}

/// Whether `system` is a generation here, or the one `wrath try` switched to.
fn ran_here(system: &str) -> bool {
    let generations = std::fs::read_dir("/wrath/system/generations")
        .into_iter()
        .flatten();
    let mut ran = generations
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    ran.push("/wrath/system/trying".into());
    ran.iter()
        .any(|path| std::fs::canonicalize(path).is_ok_and(|p| p == Path::new(system)))
}

/// Seconds since the machine started, as its clock may be set right after that.
fn uptime() -> u64 {
    let text = read_text(Path::new("/proc/uptime")).unwrap_or_default();
    text.split(['.', ' '])
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Whether everything here runs as it should, and if not, what doesn't.
fn well(node: &Node) -> Result<(), String> {
    let units = [
        "containerd",
        "kubelet",
        "kubernetes-api",
        "flanneld",
        "kube-proxy",
        "etcd",
        "kube-apiserver",
        "kube-controller-manager",
        "kube-scheduler",
    ];
    // Which of them there are depends on the node.
    for unit in units {
        let file = format!("/etc/systemd/system/{unit}.service");
        if Path::new(&file).exists() && !active(&format!("{unit}.service")) {
            return Err(format!("{unit} isn't running"));
        }
    }
    if !kubelet_healthy() {
        return Err("the kubelet isn't well".into());
    }
    if node.record.controls() {
        if node.api.kubectl(&["get", "--raw", "/readyz"]).is_err() {
            return Err("the API isn't ready".into());
        }
        if node
            .etcd
            .etcdctl(&["endpoint", "health", "--cluster"])
            .is_err()
        {
            return Err("etcd isn't healthy on every control plane".into());
        }
    }
    // What the cluster knows of a node can be from before it restarted.
    let version = output("/run/system/bin/kubelet", &["--version"]).unwrap_or_default();
    let version = version
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let boot = read_text(Path::new("/proc/sys/kernel/random/boot_id")).unwrap_or_default();
    let this = node
        .api
        .json(&["get", "node", node.name()])
        .unwrap_or_default();
    let info = &this["status"]["nodeInfo"];
    if info["kubeletVersion"] != version.as_str() || info["bootID"] != boot.trim() || !ready(&this)
    {
        return Err("the cluster doesn't have this node as ready".into());
    }
    Ok(())
}

/// Whether the kubelet says it's well, on its own port.
fn kubelet_healthy() -> bool {
    let answer = || -> std::io::Result<String> {
        let mut stream = TcpStream::connect_timeout(
            &"127.0.0.1:10248".parse().unwrap(),
            Duration::from_secs(5),
        )?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(b"GET /healthz HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")?;
        let mut said = String::new();
        stream.read_to_string(&mut said)?;
        Ok(said)
    };
    answer().is_ok_and(|said| said.starts_with("HTTP/1.1 200") || said.starts_with("HTTP/1.0 200"))
}

/// How a node gets on with an upgrade, as `upgrade` shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Goes,
    Waits,
    Held,
    Done,
    Stuck,
}

/// How each node gets on, as it notes on itself and as the turns say.
fn progress(
    nodes: &Value,
    turns: &Turns,
    asked: &str,
    late: bool,
    now: i64,
) -> Vec<(State, String)> {
    let items = nodes["items"].as_array().into_iter().flatten();
    items
        .filter_map(|node| {
            let name = node["metadata"]["name"].as_str()?;
            let turn = turns.of(name);
            let note: Value = node["metadata"]["annotations"]["wrath.build/upgrade"]
                .as_str()
                .and_then(|note| serde_json::from_str(note).ok())
                .unwrap_or_default();
            let (kind, message) = (note["kind"].as_str().unwrap_or_default(), &note["message"]);
            let message = message.as_str().unwrap_or_default();
            let answered = note["asked"] == asked;
            Some(match (&turn, answered, kind) {
                (_, true, "failed" | "held") => {
                    (State::Stuck, format!("{name} didn't upgrade: {message}"))
                }
                (Some(turn), _, _) if !turn.failed_by(now) => {
                    (State::Goes, format!("{name} is upgrading"))
                }
                (None, _, _) if kind != "done" && turns.hold_on(name).is_some() => {
                    let hold = turns.hold_on(name).expect("it's held");
                    (State::Held, held(name, &hold))
                }
                (_, false, _) if late => (State::Stuck, format!("{name} doesn't answer")),
                (_, false, _) => (State::Goes, format!("{name} hasn't begun")),
                (Some(_), true, "done") => (
                    State::Stuck,
                    format!("{name} didn't get through its upgrade"),
                ),
                (_, true, "done") => (State::Done, format!("{name} is done")),
                (_, true, "waiting") => (State::Waits, format!("{name} waits: {message}")),
                _ if ready(node) => (State::Goes, format!("{name} is getting its new system")),
                _ => (State::Stuck, format!("{name} isn't ready")),
            })
        })
        .collect()
}

/// How the upgrade gets on as a whole: going while any node goes, or waits for one that may fail.
fn overall(states: &[State], failed: u32) -> State {
    let stuck = states.iter().filter(|s| **s == State::Stuck).count();
    if states.contains(&State::Goes) {
        State::Goes
    } else if states.contains(&State::Waits) && stuck <= failed as usize {
        if stuck == 0 {
            State::Goes
        } else {
            State::Waits
        }
    } else if stuck > 0 {
        State::Stuck
    } else {
        State::Done
    }
}

/// Has every node look for a new system now rather than when its timer says, and shows how they
/// get on until the last is done. Nodes upgrade themselves and take turns, so stopping this stops
/// nothing. With `resume`, takes the turn from the nodes that didn't get through, or the one it
/// names, for the others to go on without them.
pub fn upgrade(
    layout: &Layout,
    input: &Input,
    resume: Option<Option<String>>,
) -> Result<String, Exit> {
    in_cluster(layout)?;
    let api = Api::admin();
    if let Some(named) = resume {
        return take_turns(&api, named.as_deref());
    }
    let asked = readable(true);
    let mut turns =
        Turns::read(&api).map_err(|_| Exit::error(1, "asking the nodes failed; try again"))?;
    turns.ask(&asked);
    turns
        .write(&api)
        .map_err(|_| Exit::error(1, "asking the nodes failed; try again"))?;
    println!("asked the nodes to upgrade; those that follow no repository on a timer don't");
    let began = Instant::now();
    // For nodes to say that they began, and for one that waits to go on while another is stuck.
    let (answer, idle_for) = (Duration::from_secs(180), Duration::from_secs(300));
    let mut idle = Instant::now() + idle_for;
    let mut told = String::new();
    loop {
        // Each node notes on itself how it got on, as `kube report` sees it. The control plane
        // this runs on may restart too, so a question that isn't answered is asked again.
        if let (Ok(nodes), Ok(turns)) = (api.json(&["get", "nodes"]), Turns::read(&api)) {
            let late = began.elapsed() > answer;
            let now = progress(&nodes, &turns, &asked, late, unix_now());
            let said: String = now.iter().map(|(_, line)| format!("{line}\n")).collect();
            if said != told {
                if !told.is_empty() {
                    println!();
                }
                print!("{said}");
                let _ = std::io::stdout().flush();
                told = said;
            }
            let states: Vec<State> = now.iter().map(|(state, _)| *state).collect();
            let mut state = overall(&states, input.upgrades.failed);
            // Those that wait look again every two minutes, and may go on without one that's
            // stuck. If none has after five, they wait for that one, so it ends here too.
            if state == State::Goes {
                idle = Instant::now() + idle_for;
            }
            if state == State::Waits && Instant::now() >= idle {
                state = State::Stuck;
            }
            match state {
                State::Done if states.contains(&State::Held) => {
                    return Ok(
                        "the nodes held back upgrade once `wrath kube release` lets them".into(),
                    );
                }
                State::Done => return Ok(String::new()),
                State::Stuck => {
                    return Err(Exit::error(
                        1,
                        "not every node upgraded; `kube health` says what's wrong, and `kube \
                         upgrade --resume` goes on without a node that has its turn",
                    ));
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Takes the turn from the nodes that didn't get through, or from `named`.
fn take_turns(api: &Api, named: Option<&str>) -> Result<String, Exit> {
    let mut turns = Turns::read(api).map_err(|_| Exit::error(1, "the API doesn't answer"))?;
    let now = unix_now();
    let having = turns.all();
    if having.is_empty() {
        return Ok("no node has its turn, so nothing waits for one".into());
    }
    // One alone is who the rest wait for, whether or not it says it failed.
    let taken: Vec<String> = having
        .iter()
        .filter(|(name, turn)| match named {
            Some(named) => name == named,
            None => having.len() == 1 || turn.failed_by(now),
        })
        .map(|(name, _)| name.clone())
        .collect();
    if taken.is_empty() {
        let names: Vec<&str> = having.iter().map(|(name, _)| name.as_str()).collect();
        let names = names.join(", ");
        return Err(Exit::error(
            1,
            match named {
                Some(named) => {
                    format!("{named} has no turn to take; the nodes that have one: {names}")
                }
                None => {
                    format!("no node with a turn failed; name one with `--resume NODE`: {names}")
                }
            },
        ));
    }
    for name in &taken {
        turns.remove(name);
    }
    turns
        .write(api)
        .map_err(|_| Exit::error(1, "the turns changed just now; look again"))?;
    Ok(format!(
        "took the turn from {}, and the other nodes go on; `kubectl uncordon` lets pods back on a \
         node once it's well",
        taken.join(" ")
    ))
}

/// Keeps `node`, or every node, from taking a turn until `release`. A node that has one goes on
/// with it.
pub fn hold(layout: &Layout, node: Option<&str>, why: &str) -> Result<String, Exit> {
    in_cluster(layout)?;
    let api = Api::admin();
    let hold = Hold {
        by: caller(),
        since: readable(false),
        why: why.to_owned(),
    };
    let had = retry(5, || {
        let mut turns = Turns::read(&api)?;
        turns.hold(node, &hold);
        turns.write(&api).map(|()| turns.all())
    })
    .map_err(|why| Exit::error(1, format!("holding upgrades back failed: {why}")))?;
    let release = node.map_or("`wrath kube release`".into(), |n| {
        format!("`wrath kube release {n}`")
    });
    let going: Vec<&str> = had
        .iter()
        .filter(|(name, _)| node.is_none_or(|node| node == name))
        .map(|(name, _)| name.as_str())
        .collect();
    let mut said = match node {
        Some(node) => format!("{node} takes no turn to upgrade until {release}"),
        None => format!("no node takes a turn to upgrade until {release}"),
    };
    if !going.is_empty() {
        said.push_str(&format!(
            "; {} goes on with the turn it has",
            going.join(", ")
        ));
    }
    Ok(said)
}

/// Lets `node`, or every node, take a turn again.
pub fn release(layout: &Layout, node: Option<&str>) -> Result<String, Exit> {
    in_cluster(layout)?;
    let api = Api::admin();
    let was = retry(5, || {
        let mut turns = Turns::read(&api)?;
        let was = turns.release(node);
        if was {
            turns.write(&api)?;
        }
        Ok::<_, String>(was)
    })
    .map_err(|why| Exit::error(1, format!("releasing upgrades failed: {why}")))?;
    let who = node.unwrap_or("every node");
    Ok(if was {
        format!("{who} may take a turn to upgrade again")
    } else {
        format!("nothing held {who} back")
    })
}

fn in_cluster(layout: &Layout) -> Result<(), Exit> {
    Membership::read_control_plane(&layout.record())?;
    if !Path::new(ETCD_JOINED).exists() {
        return Err(Exit::error(1, "this control plane is in no cluster yet"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn turns(entries: &[(&str, i64, bool, bool)]) -> Turns {
        let data: serde_json::Map<String, Value> = entries
            .iter()
            .map(|(name, at, alone, failed)| {
                let turn = Turn {
                    since: format!("since {name}"),
                    at: *at,
                    alone: *alone,
                    failed: *failed,
                    ..Turn::default()
                };
                (
                    format!("turn.{name}"),
                    Value::String(serde_json::to_string(&turn).unwrap()),
                )
            })
            .collect();
        Turns::from(json!({ "data": data }))
    }

    #[test]
    fn a_turn_waits_for_control_planes_failures_and_the_number_of_workers() {
        let limits = Limits {
            workers: 2,
            failed: 0,
        };
        let now = 10_000;
        assert_eq!(waits(&turns(&[]), "w1", false, &limits, now), None);
        assert_eq!(
            waits(
                &turns(&[("w1", now, false, false)]),
                "w1",
                true,
                &limits,
                now
            ),
            None
        );
        assert_eq!(
            waits(
                &turns(&[("cp1", now, true, false)]),
                "w1",
                false,
                &limits,
                now
            )
            .unwrap(),
            "cp1 is upgrading, since since cp1"
        );
        assert_eq!(
            waits(
                &turns(&[("w2", now, false, false)]),
                "cp1",
                true,
                &limits,
                now
            )
            .unwrap(),
            "w2 is upgrading, since since w2"
        );
        assert_eq!(
            waits(
                &turns(&[("w2", now, false, false)]),
                "w1",
                false,
                &limits,
                now
            ),
            None
        );
        assert_eq!(
            waits(
                &turns(&[("w2", now, false, true)]),
                "w1",
                false,
                &limits,
                now
            )
            .unwrap(),
            "w2 didn't get through an upgrade"
        );
        let old = now - crate::turns::TOO_LONG - 1;
        assert_eq!(
            waits(
                &turns(&[("w2", old, false, false)]),
                "w1",
                false,
                &limits,
                now
            )
            .unwrap(),
            "w2 didn't get through an upgrade"
        );
        let two = turns(&[("w2", now, false, false), ("w3", now, false, false)]);
        assert_eq!(
            waits(&two, "w1", false, &limits, now).unwrap(),
            "2 workers are upgrading, and no more go at once"
        );
        let limits = Limits {
            workers: 1,
            failed: 0,
        };
        assert_eq!(
            waits(
                &turns(&[("w2", now, false, false)]),
                "w1",
                false,
                &limits,
                now
            )
            .unwrap(),
            "w2 is upgrading, since since w2"
        );
    }

    fn node(name: &str, note: Option<Value>, ready: bool) -> Value {
        let mut annotations = json!({});
        if let Some(note) = note {
            annotations["wrath.build/upgrade"] = Value::String(note.to_string());
        }
        let status = if ready { "True" } else { "False" };
        json!({
            "metadata": { "name": name, "annotations": annotations },
            "status": { "conditions": [{ "type": "Ready", "status": status }] },
        })
    }

    #[test]
    fn each_node_says_how_it_gets_on() {
        let asked = "2026-12-15 09:00:00";
        let note = |kind: &str, message: &str| {
            Some(json!({ "asked": asked, "kind": kind, "message": message }))
        };
        let nodes = json!({ "items": [
            node("cp1", note("done", ""), true),
            node("cp2", None, true),
            node("cp3", note("failed", "a build failed"), true),
            node("w1", note("waiting", "cp2 is upgrading"), true),
            node("w2", note("started", ""), false),
            node("w3", note("started", ""), true),
        ]});
        let mut turns = turns(&[]);
        let said = progress(&nodes, &turns, asked, false, 0);
        let states: Vec<State> = said.iter().map(|(state, _)| *state).collect();
        assert_eq!(
            states,
            [
                State::Done,
                State::Goes,
                State::Stuck,
                State::Waits,
                State::Stuck,
                State::Goes
            ]
        );
        assert_eq!(said[2].1, "cp3 didn't upgrade: a build failed");
        assert_eq!(said[1].1, "cp2 hasn't begun");
        let late = progress(&nodes, &turns, asked, true, 0);
        assert_eq!(late[1], (State::Stuck, "cp2 doesn't answer".into()));
        let hold = Hold {
            by: "alice".into(),
            since: "today".into(),
            why: String::new(),
        };
        turns.hold(Some("cp2"), &hold);
        let held = progress(&nodes, &turns, asked, true, 0);
        assert_eq!(
            held[1],
            (
                State::Held,
                "alice holds cp2 back from upgrading, since today".into()
            )
        );
    }

    #[test]
    fn the_upgrade_goes_on_while_any_node_does_or_waits_within_what_may_fail() {
        use State::*;
        assert_eq!(overall(&[Done, Goes, Stuck], 0), Goes);
        assert_eq!(overall(&[Done, Waits], 0), Goes);
        assert_eq!(overall(&[Waits, Stuck], 1), Waits);
        assert_eq!(overall(&[Waits, Stuck], 0), Stuck);
        assert_eq!(overall(&[Done, Held], 0), Done);
        assert_eq!(overall(&[Done, Done], 0), Done);
    }

    #[test]
    fn a_systems_checks_decide_whether_a_node_goes_on() {
        use std::os::unix::fs::PermissionsExt as _;
        let system = tempfile::tempdir().unwrap();
        let dir = system.path().join("etc/wrath");
        std::fs::create_dir_all(&dir).unwrap();
        let list = |text: &str| std::fs::write(dir.join("commands.json"), text).unwrap();
        list("{}");
        assert!(checks(system.path()).is_ok(), "it has none");

        list(r#"{"updates check": {"run": "etc/wrath/check", "path": "", "input": "etc/in"}}"#);
        let said = |body: &str| {
            let script = dir.join("check");
            std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            checks(system.path()).map_err(|exit| (exit.code, exit.message))
        };
        let same = "[ \"$WRATH_INPUT\" = \"$WRATH_SYSTEM/etc/in\" ]";
        assert_eq!(said(same), Ok(()));
        let waits = "echo 2 left; echo check storage: copying; exit 75";
        assert_eq!(said(waits), Err((75, "check storage: copying".to_owned())));
        let no = "echo check storage: a disk is gone; exit 1";
        let why = "check storage: a disk is gone";
        assert_eq!(said(no), Err((1, why.to_owned())));
        let silent = "`wrath updates check` failed";
        assert_eq!(said("exit 3"), Err((1, silent.to_owned())));
        std::fs::remove_file(dir.join("check")).unwrap();
        assert!(checks(system.path()).is_err(), "one that can't run");
    }

    #[test]
    fn the_api_is_beside_etcd() {
        assert_eq!(api_at("https://10.0.0.2:2379"), "https://10.0.0.2:6443");
    }
}
