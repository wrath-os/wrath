//! Whether the whole cluster is well, as a control plane sees it, and what isn't.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::admission::ETCD_JOINED;
use crate::cluster::{Api, Etcd, Member};
use crate::exit::Exit;
use crate::input::Input;
use crate::paths::Layout;
use crate::reach::CONDITION;
use crate::record::Membership;
use crate::system::unix_now;
use crate::turns::Turns;
use crate::upgrade::held;

/// Says whether the whole cluster is well, and what isn't. With `wait`, until it is, or for 15
/// minutes.
pub fn health(layout: &Layout, input: &Input, wait: bool) -> Result<String, Exit> {
    let record = Membership::read_control_plane(&layout.record())?;
    let api = Api::admin();
    let ends = Instant::now() + Duration::from_secs(900);
    loop {
        let found = wrong(&record, &api);
        if found.is_empty() {
            break;
        }
        if !wait || Instant::now() >= ends {
            let found = [found, holds(&api)].concat();
            return Err(Exit::said(1, found.join("\n")));
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    let mut said = vec!["the cluster is well".to_owned()];
    let nodes = api.json(&["get", "nodes"])?;
    let mut versions: BTreeMap<String, usize> = BTreeMap::new();
    for node in nodes["items"].as_array().into_iter().flatten() {
        let version = node["status"]["nodeInfo"]["kubeletVersion"]
            .as_str()
            .unwrap_or_default();
        *versions.entry(version.to_owned()).or_default() += 1;
    }
    for (version, count) in versions {
        let runs = if count == 1 { "node runs" } else { "nodes run" };
        said.push(format!("{count} {runs} Kubernetes {version}"));
    }
    if !input.behave_as.is_empty() {
        said.push(format!(
            "control planes are on {} and can go back to {}, until `behave_as` is taken out",
            input.version, input.behave_as
        ));
    }
    said.extend(holds(&api));
    Ok(said.join("\n"))
}

/// Who holds which nodes back from upgrading, a line each.
fn holds(api: &Api) -> Vec<String> {
    let holds = Turns::read(api)
        .map(|turns| turns.holds())
        .unwrap_or_default();
    holds
        .iter()
        .map(|(node, hold)| held(node.as_deref().unwrap_or("every node"), hold))
        .collect()
}

/// What's wrong, a line each.
fn wrong(record: &Membership, api: &Api) -> Vec<String> {
    if !Path::new(ETCD_JOINED).exists() {
        return vec!["this control plane is in no cluster yet".into()];
    }
    let Ok(nodes) = api.json(&["get", "nodes"]) else {
        return vec!["the API doesn't answer on this control plane".into()];
    };
    let etcd = Etcd::here();
    let Ok(members) = etcd.members(false) else {
        return vec!["etcd doesn't answer on this control plane".into()];
    };
    let mut found = out_of_space(&etcd, &members);
    for (name, address) in &record.control_planes {
        match members.iter().find(|member| member.name == *name) {
            None => found.push(format!("{name} isn't among etcd's members")),
            Some(member) if member.learner => found.push(format!("etcd on {name} is catching up")),
            Some(_) => {
                if !Etcd::at(&format!("https://{address}:2379")).healthy() {
                    found.push(format!("etcd isn't healthy on {name}"));
                }
            }
        }
        let other = api.on(&format!("https://{address}:6443"));
        if other.kubectl(&["get", "--raw", "/readyz"]).is_err() {
            found.push(format!("the API isn't ready on {name}"));
        }
    }
    found.extend(nodes_wrong(&nodes));
    if let Ok(turns) = Turns::read(api) {
        let now = unix_now();
        for (name, turn) in turns.all() {
            found.push(if turn.failed_by(now) {
                format!(
                    "{name} didn't get through its upgrade, which began {}",
                    turn.since
                )
            } else {
                format!("{name} is upgrading, since {}", turn.since)
            });
        }
    }
    found
}

/// The members whose etcd is out of space.
pub fn out_of_space(etcd: &Etcd, members: &[Member]) -> Vec<String> {
    let alarms = etcd.json(&["alarm", "list"]).unwrap_or_default();
    let alarms = alarms["alarms"].as_array().into_iter().flatten();
    alarms
        .filter(|alarm| alarm["alarm"] == 1)
        .filter_map(|alarm| {
            let id = alarm["memberID"].as_u64()?;
            let member = members.iter().find(|member| member.id == id)?;
            Some(format!("etcd on {} is out of space", member.name))
        })
        .collect()
}

/// The nodes that aren't ready, take no new pods, or say other nodes' pods don't answer them.
fn nodes_wrong(nodes: &Value) -> Vec<String> {
    let mut found = Vec::new();
    for node in nodes["items"].as_array().into_iter().flatten() {
        let name = node["metadata"]["name"].as_str().unwrap_or_default();
        let conditions = node["status"]["conditions"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let not_ready = conditions.iter();
        for condition in not_ready.filter(|c| c["type"] == "Ready" && c["status"] != "True") {
            let message = condition["message"].as_str().unwrap_or_default();
            found.push(format!("{name} isn't ready: {message}"));
        }
        let unreached = conditions.iter();
        for condition in unreached.filter(|c| c["type"] == CONDITION && c["status"] == "False") {
            let message = condition["message"].as_str().unwrap_or_default();
            found.push(format!("{name}: {message}"));
        }
        if node["spec"]["unschedulable"] == true {
            found.push(format!("{name} takes no new pods"));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn nodes_not_ready_taking_no_pods_or_unreached_are_wrong() {
        let nodes = json!({ "items": [
            { "metadata": { "name": "cp1" },
              "status": { "conditions": [{ "type": "Ready", "status": "True" }] } },
            { "metadata": { "name": "w1" }, "spec": { "unschedulable": true },
              "status": { "conditions": [{ "type": "Ready", "status": "False",
                "message": "the kubelet stopped posting" }] } },
            { "metadata": { "name": "w2" },
              "status": { "conditions": [{ "type": "Ready", "status": "True" },
                { "type": "PodNetwork", "status": "False",
                  "message": "pods on cp1 don't answer" }] } },
        ]});
        assert_eq!(
            nodes_wrong(&nodes),
            [
                "w1 isn't ready: the kubelet stopped posting",
                "w1 takes no new pods",
                "w2: pods on cp1 don't answer",
            ]
        );
    }
}
