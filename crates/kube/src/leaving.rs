//! How a machine leaves its cluster, by itself with `leave`, or when it won't be back, by another
//! control plane's `forget`.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::admission::ETCD_JOINED;
use crate::cluster::{Api, Etcd, Member};
use crate::paths::Layout;
use crate::record::{Lock, Membership, Source};
use crate::system::{now_text, output, remove, retry, systemctl};

/// Takes this machine out of its cluster: moves its pods to other nodes, gives up its vote if it's
/// a control plane, stops what's left, and removes what it had of the cluster, its keys too. With
/// `force`, it doesn't wait for pods to move. With `erase`, the last control plane goes as well,
/// and the cluster with it. Snapshots stay. A machine its configuration doesn't name a cluster for
/// then waits to be given one, as it does when it starts.
pub fn leave(
    layout: &Layout,
    assignable: bool,
    force: bool,
    erase: bool,
) -> Result<String, String> {
    // Nothing else changes the node meanwhile, such as `kube prepare` writing back what this
    // removes.
    let _lock = Lock::take(layout)?;
    let Some(record) = Membership::read(&layout.record())? else {
        return Err("this machine is in no cluster".into());
    };
    let (name, cluster) = (&record.name, &record.cluster);
    let joined = Path::new(ETCD_JOINED).exists();
    let peer = format!("https://{}:2380", record.address);
    let mut others = String::new();
    if record.controls() {
        // etcd knows best which others there are. The record's list is up to half a minute
        // behind, and is what's left to go by when etcd doesn't run here.
        others = match joined.then(|| Etcd::here().within(10).members(false)) {
            Some(Ok(members)) => voters_besides(&members, &peer),
            _ => others_in(&record),
        };
        if others.is_empty() && !erase && joined {
            return Err(format!(
                "{name} is {cluster}'s only control plane; `wrath kube leave --erase` ends the \
                 cluster and what's in it"
            ));
        }
    }
    if !force {
        move_pods(name)?;
    }
    if record.controls() && !erase && joined {
        // Its API closes first: without etcd it would take connections it can't answer, for a
        // while.
        systemctl("stop", &["kube-apiserver.service"])?;
        let stay = |why: String| {
            let _ = systemctl("start", &["kube-apiserver.service"]);
            why
        };
        let etcd = Etcd::at(&others).within(10);
        let members = etcd.members(false).map_err(|_| {
            stay(format!(
                "the other control planes' etcd doesn't answer, so {name} can't give up its vote"
            ))
        })?;
        if let Some(mine) = members.iter().find(|member| member.peers.contains(&peer)) {
            etcd.remove(mine.id).map_err(|_| {
                stay(format!(
                    "etcd doesn't let {name} go, as too few control planes would be left"
                ))
            })?;
        }
    }
    systemctl("stop", &["kubelet.service"])?;
    // Pods go on without the kubelet, so they're stopped on their own.
    if output("crictl", &["rmp", "--all", "--force"]).is_err() {
        eprintln!("some pods didn't stop; a reboot ends them");
    }
    systemctl("stop", &["kubernetes.service", "kubernetes.target"])?;
    // The next cluster gives this node other addresses for its pods, and may connect them with
    // another network, so what a network installed in the cluster left goes too.
    for link in NETWORK_LINKS {
        let _ = output("ip", &["link", "delete", link]);
    }
    for config in unmanaged(Path::new(CNI_CONFIGS)) {
        remove(&config)?;
    }
    let state = layout.state();
    let mut gone = vec![
        "/var/lib/cni",
        "/run/flannel",
        "/run/kubernetes",
        "/var/lib/kubelet/pki",
        "/var/lib/kubelet/kubeconfig",
        "/var/lib/kubelet/cpu_manager_state",
        "/var/lib/kubelet/memory_manager_state",
    ];
    if record.controls() {
        gone.push("/var/lib/etcd/member");
    }
    for path in gone {
        remove(Path::new(path))?;
    }
    let mut kept = vec!["membership.json", "asked", "bootstrap"];
    if record.controls() {
        kept.extend(["pki", "keys.json"]);
    }
    for file in kept {
        remove(&state.join(file))?;
    }
    // It waits to be given a cluster again, as it would once it starts, unless its configuration
    // names the cluster, which it would join again at once.
    if assignable {
        systemctl("start", &["--no-block", "kubernetes.target"])?;
    }
    Ok(if erase {
        format!("{name} left {cluster}, which is gone")
    } else {
        format!(
            "{name} left {cluster}; `wrath kube forget {name}` on a control plane takes out its \
             name"
        )
    })
}

/// The interfaces networks that connect pods make on a node: flannel's, and Cilium's.
const NETWORK_LINKS: [&str; 6] = [
    "cni0",
    "flannel.1",
    "flannel-wg",
    "cilium_host",
    "cilium_vxlan",
    "cilium_geneve",
];

/// Where the container runtime finds how pods are connected.
const CNI_CONFIGS: &str = "/etc/cni/net.d";

/// The files in `dir` the system didn't put there, as a network installed in the cluster writes
/// its configuration. The system's own are links to where it keeps its files.
fn unmanaged(dir: &Path) -> Vec<std::path::PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let theirs = entries.filter(|entry| entry.file_type().is_ok_and(|kind| !kind.is_symlink()));
    theirs.map(|entry| entry.path()).collect()
}

/// Keeps new pods off `name`, and evicts those it has, but for a DaemonSet's and the node's own,
/// which stay with it.
fn move_pods(name: &str) -> Result<(), String> {
    let api = Api::node();
    let hint = "`wrath kube leave --force` leaves without waiting";
    api.kubectl(&["cordon", name])
        .map_err(|_| format!("the cluster can't keep new pods off {name}; {hint}"))?;
    let ends = Instant::now() + Duration::from_secs(600);
    loop {
        let selector = format!("--field-selector=spec.nodeName={name}");
        let pods = api.json(&["get", "pods", "-A", &selector])?;
        let moving: Vec<(String, String)> = pods["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|pod| {
                !matches!(
                    pod["status"]["phase"].as_str(),
                    Some("Succeeded" | "Failed")
                )
            })
            .filter(|pod| !stays(pod))
            .filter_map(|pod| {
                let meta = &pod["metadata"];
                Some((
                    meta["namespace"].as_str()?.to_owned(),
                    meta["name"].as_str()?.to_owned(),
                ))
            })
            .collect();
        if moving.is_empty() {
            return Ok(());
        }
        if Instant::now() > ends {
            return Err(format!(
                "not all pods moved off {name} in 10 minutes; {hint}"
            ));
        }
        for (namespace, pod) in moving {
            let eviction = json!({
                "apiVersion": "policy/v1",
                "kind": "Eviction",
                "metadata": { "namespace": namespace, "name": pod },
            });
            let at = format!("/api/v1/namespaces/{namespace}/pods/{pod}/eviction");
            let _ = api.create(&eviction, &["--raw", &at]);
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Whether a pod stays with its node: a DaemonSet's, or the node's own.
fn stays(pod: &Value) -> bool {
    pod["metadata"]["ownerReferences"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|owner| {
            owner["controller"] == true
                && matches!(owner["kind"].as_str(), Some("DaemonSet" | "Node"))
        })
}

/// The client addresses of the members that vote, but for the one at `peer`.
fn voters_besides(members: &[Member], peer: &str) -> String {
    members
        .iter()
        .filter(|member| !member.learner && !member.peers.iter().any(|at| at == peer))
        .flat_map(|member| member.clients.iter().cloned())
        .collect::<Vec<_>>()
        .join(",")
}

/// The other control planes' etcd, as the record lists them.
pub fn others_in(record: &Membership) -> String {
    record
        .control_planes
        .iter()
        .filter(|(name, _)| **name != record.name)
        .map(|(_, address)| format!("https://{address}:2379"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Takes a machine that won't be back out of the cluster: its node, and its vote in etcd.
pub fn forget(layout: &Layout, name: &str) -> Result<String, String> {
    let record = Membership::read_control_plane(&layout.record())?;
    if name.is_empty() || name.starts_with('-') {
        return Err(format!("`{name}` isn't a machine's name"));
    }
    if name == record.name {
        return Err("run this on another control plane than the one to forget".into());
    }
    // A member that never started has no name, only its address.
    let peer = record
        .control_planes
        .get(name)
        .map(|address| format!("https://{address}:2380"));
    let etcd = Etcd::here();
    for member in etcd.members(false)? {
        let unnamed_there = member.name.is_empty()
            && peer
                .as_ref()
                .is_some_and(|peer| member.peers.contains(peer));
        if member.name == name || unnamed_there {
            etcd.remove(member.id)?;
            println!("removed {name} from etcd");
        }
    }
    // One that was let in can't come back with the certificate it has.
    let api = Api::admin();
    let assigned = record.from == Source::Admission;
    retry(5, || {
        let mut machines = api.machines()?;
        if machines.forget(name, assigned.then(now_text).as_deref()) {
            api.replace(machines.value())?;
        }
        Ok::<_, String>(())
    })
    .map_err(|_| format!("writing down that {name} is gone failed"))?;
    Ok(api
        .kubectl(&["delete", "node", "--ignore-not-found", "--", name])?
        .trim_end()
        .to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, peer: &str, learner: bool) -> Member {
        serde_json::from_value(json!({
            "ID": 1, "name": name, "peerURLs": [peer], "isLearner": learner,
            "clientURLs": [peer.replace("2380", "2379")],
        }))
        .unwrap()
    }

    #[test]
    fn those_that_vote_besides_this_one_are_the_others() {
        let members = [
            member("cp1", "https://10.0.0.1:2380", false),
            member("cp2", "https://10.0.0.2:2380", false),
            member("cp3", "https://10.0.0.3:2380", true),
        ];
        assert_eq!(
            voters_besides(&members, "https://10.0.0.1:2380"),
            "https://10.0.0.2:2379"
        );
    }

    #[test]
    fn what_a_network_in_the_cluster_wrote_goes_and_the_systems_own_stays() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("05-cilium.conflist"), "{}").unwrap();
        std::os::unix::fs::symlink(
            "/etc/.wrath/cni/net.d/10-flannel.conflist",
            dir.path().join("10-flannel.conflist"),
        )
        .unwrap();
        assert_eq!(
            unmanaged(dir.path()),
            [dir.path().join("05-cilium.conflist")]
        );
        assert!(unmanaged(&dir.path().join("none")).is_empty());
    }

    #[test]
    fn a_daemon_sets_pods_and_the_nodes_own_stay() {
        let owned = |kind: &str, controller: bool| {
            let owner = json!({ "kind": kind, "controller": controller });
            json!({ "metadata": { "ownerReferences": [owner] } })
        };
        assert!(stays(&owned("DaemonSet", true)));
        assert!(stays(&owned("Node", true)));
        assert!(!stays(&owned("ReplicaSet", true)));
        assert!(!stays(&owned("DaemonSet", false)));
        assert!(!stays(&json!({ "metadata": {} })));
    }
}
