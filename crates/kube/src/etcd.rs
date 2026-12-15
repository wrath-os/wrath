//! How this machine's etcd starts when it has nothing: as the first member of a new cluster, when
//! someone asked for one here with `kube bootstrap` or its configuration has only one control
//! plane, or as a learner in the cluster the other control planes have. Until there is one, it
//! waits. Once a learner has caught up, `promote` gives it its vote.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wrath_whole::replace;

use crate::admission::ETCD_JOINED;
use crate::cluster::{Etcd, Member};
use crate::leaving::others_in;
use crate::paths::Layout;
use crate::record::{Membership, Source};
use crate::system::remove;

/// Beside etcd's data while it differs from most control planes', so it goes when the data does.
const DIFFERS: &str = "/var/lib/etcd/member/differs";

/// Writes what etcd reads when it has no data, once it knows how to start.
pub fn start(layout: &Layout) -> Result<(), String> {
    let record = Membership::read(&layout.record())?.ok_or("this machine is in no cluster")?;
    let asked = layout.state().join("bootstrap");
    let peer = format!("https://{}:2380", record.address);
    let others = others_in(&record);
    let etcd = Etcd::at(&others);
    // What's left of a start that failed would have etcd begin a cluster of its own.
    if !Path::new(ETCD_JOINED).exists() {
        remove(Path::new("/var/lib/etcd/member"))?;
    }
    let mut said = false;
    loop {
        if Path::new(DIFFERS).exists() {
            if !said {
                println!("its data isn't what most control planes have, so it doesn't start");
            }
            said = true;
            std::thread::sleep(Duration::from_secs(3));
            continue;
        }
        // It has a cluster's state, from before or from a snapshot `kube bootstrap` restored.
        if Path::new(ETCD_JOINED).exists() {
            return remove(&asked);
        }
        // Someone may have asked here, and then made the cluster on another control plane instead.
        if asked.exists() && !others.is_empty() && etcd.members(true).is_ok() {
            remove(&asked)?;
        }
        // One that was let into a cluster never makes its own, whatever it knows of the others.
        if asked.exists() || (others.is_empty() && record.from != Source::Admission) {
            remove(&asked)?;
            println!("starting a new cluster");
            return begin(layout, &record, "new", &format!("{}={peer}", record.name));
        }
        let listed = if others.is_empty() {
            Err("no other control plane is known yet".to_owned())
        } else {
            etcd.members(false)
        };
        let why = match listed {
            Ok(members) => {
                // This machine has no data, so a member with its address or name is one that's
                // gone.
                for gone in members
                    .iter()
                    .filter(|m| m.peers.contains(&peer) || m.name == record.name)
                {
                    etcd.remove(gone.id)?;
                }
                // One learner at a time: with another catching up, this waits its turn.
                match etcd.add_learner(&record.name, &peer) {
                    Ok(()) => {
                        let members = etcd.members(false)?;
                        println!("joining as a learner");
                        let all = initial_cluster(&members, &record.name, &peer);
                        return begin(layout, &record, "existing", &all);
                    }
                    Err(why) => why,
                }
            }
            Err(why) => why,
        };
        if !said {
            println!(
                "waiting for a cluster to join, or for `wrath kube bootstrap` to make one here: \
                 {why}"
            );
            said = true;
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Gives this machine's member its vote once it has caught up. Those that have one already, and
/// the one that began the cluster, have nothing to do.
pub fn promote(layout: &Layout) -> Result<(), String> {
    let record = Membership::read(&layout.record())?.ok_or("this machine is in no cluster")?;
    let others = others_in(&record);
    if others.is_empty() {
        return Ok(());
    }
    let peer = format!("https://{}:2380", record.address);
    let etcd = Etcd::at(&others);
    loop {
        let members = etcd.members(false).unwrap_or_default();
        match members.iter().find(|member| member.peers.contains(&peer)) {
            Some(mine) if !mine.learner => return Ok(()),
            Some(mine) => {
                let _ = etcd.promote(mine.id);
            }
            None => {}
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// `NAME=PEER` for each member, and this one's name, which it has none of until it starts.
fn initial_cluster(members: &[Member], name: &str, peer: &str) -> String {
    members
        .iter()
        .map(|member| {
            if member.peers.iter().any(|at| at == peer) {
                format!("{name}={peer}")
            } else {
                format!(
                    "{}={}",
                    member.name,
                    member.peers.first().map_or("", String::as_str)
                )
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// What etcd reads when it has no data. The token gives every new cluster an id of its own, so
/// members of one that was here before don't take this one for theirs.
fn begin(layout: &Layout, record: &Membership, state: &str, members: &str) -> Result<(), String> {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let env = format!(
        "ETCD_INITIAL_CLUSTER_TOKEN={}-{since}\nETCD_INITIAL_CLUSTER_STATE={state}\n\
         ETCD_INITIAL_CLUSTER={members}\nETCD_INITIAL_ADVERTISE_PEER_URLS=https://{}:2380\n",
        record.name, record.address
    );
    let path = layout.run().join("etcd.env");
    replace(&path, env, 0o600).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_learner_starts_with_every_member_and_its_own_name() {
        let members: Vec<Member> = serde_json::from_value(json!([
            { "ID": 1, "name": "cp1", "peerURLs": ["https://10.0.0.1:2380"] },
            { "ID": 2, "peerURLs": ["https://10.0.0.3:2380"], "isLearner": true },
        ]))
        .unwrap();
        assert_eq!(
            initial_cluster(&members, "cp3", "https://10.0.0.3:2380"),
            "cp1=https://10.0.0.1:2380,cp3=https://10.0.0.3:2380"
        );
    }
}
