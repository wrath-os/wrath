//! Whether pods on the other nodes answer this one: each node has a probe pod, and a node pings
//! some of the others' every report, those that didn't answer last time among them.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use wrath_whole::replace;

use crate::cluster::Api;
use crate::system::unix_now;

/// The headless Service in `kube-system` whose endpoints are the probe pods, one a node.
const PROBES: &str = "wrath-probe";
/// The condition each node sets on itself to say whether the others' pods answer it.
pub const CONDITION: &str = "PodNetwork";
/// The nodes whose pods didn't answer the last time.
const UNANSWERED: &str = "/run/wrath/status/kubernetes/unanswered";
/// How many nodes' pods each report pings, besides those that didn't answer last time.
const MOST: usize = 8;
/// Seconds between reports, so each one pings the next nodes along.
const EVERY: i64 = 30;

/// The nodes whose probe pods don't answer `me`, or `None` when that can't be said: the cluster
/// has no probe pods yet, or `ping` doesn't run. Sets the node's condition to say so when that
/// changed.
pub fn unanswered(api: &Api, me: &str, node: &Value) -> Option<Vec<String>> {
    let endpoints = api
        .json(&["-n", "kube-system", "get", "endpoints", PROBES])
        .ok()?;
    // A node that's gone or isn't ready is said to be so already, and its pods aren't expected to
    // answer.
    let nodes = api.json(&["get", "nodes"]).ok()?;
    let probes = probes(&endpoints, me, &ready(&nodes));
    if probes.is_empty() {
        return None;
    }
    let before: BTreeSet<String> = std::fs::read_to_string(UNANSWERED)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let turn = u64::try_from(unix_now() / EVERY).unwrap_or(0);
    let pinged = chosen(&probes, &before, turn, MOST);
    // Whether each answered, or `None` where `ping` didn't run, which says nothing about them.
    let answers: Vec<(&String, Option<bool>)> = std::thread::scope(|scope| {
        let pings: Vec<_> = pinged
            .iter()
            .map(|(name, address)| {
                scope.spawn(move || {
                    let ping = Command::new("ping")
                        .args(["-c", "1", "-W", "1", "-q", address])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    (name, ping.ok().map(|status| status.success()))
                })
            })
            .collect();
        pings
            .into_iter()
            .filter_map(|ping| ping.join().ok())
            .collect()
    });
    if answers.iter().any(|(_, answered)| answered.is_none()) {
        eprintln!("can't run `ping`, so it can't be said whether other nodes' pods answer");
        return None;
    }
    let silent: Vec<String> = answers
        .into_iter()
        .filter(|(_, answered)| *answered == Some(false))
        .map(|(name, _)| name.clone())
        .collect();
    // A write that fails only means the next report pings them again by turn.
    let _ = replace(Path::new(UNANSWERED), silent.join("\n"), 0o644);
    if let Some(patch) = condition(node, &silent)
        && let Err(why) = api.kubectl(&[
            "patch",
            "node",
            me,
            "--subresource=status",
            "--type=strategic",
            "-p",
            &patch.to_string(),
        ])
    {
        eprintln!("saying whether other nodes' pods answer: {why}");
    }
    Some(silent)
}

/// What a node whose probe pods don't answer is told, as `pods on w1 and w2 don't answer`.
pub fn said(silent: &[String]) -> String {
    let names = match silent {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    format!("pods on {names} don't answer")
}

/// The nodes that are ready.
fn ready(nodes: &Value) -> BTreeSet<String> {
    let nodes = nodes["items"].as_array().into_iter().flatten();
    nodes
        .filter(|node| {
            let mut conditions = node["status"]["conditions"]
                .as_array()
                .into_iter()
                .flatten();
            conditions.any(|c| c["type"] == "Ready" && c["status"] == "True")
        })
        .filter_map(|node| node["metadata"]["name"].as_str().map(str::to_owned))
        .collect()
}

/// Each other ready node's probe pod address, by node name, from the probes' endpoints.
fn probes(endpoints: &Value, me: &str, ready: &BTreeSet<String>) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for subset in endpoints["subsets"].as_array().into_iter().flatten() {
        let answering = subset["addresses"].as_array().into_iter().flatten();
        let unready = subset["notReadyAddresses"].as_array().into_iter().flatten();
        for address in answering.chain(unready) {
            let (Some(node), Some(ip)) = (address["nodeName"].as_str(), address["ip"].as_str())
            else {
                continue;
            };
            let new = !found.iter().any(|(name, _)| name == node);
            if node != me && ready.contains(node) && new {
                found.push((node.to_owned(), ip.to_owned()));
            }
        }
    }
    found.sort();
    found
}

/// The probes to ping on `turn`: `most` of them, moving along by turn, and those `before` that
/// didn't answer last time.
fn chosen<'a>(
    probes: &'a [(String, String)],
    before: &BTreeSet<String>,
    turn: u64,
    most: usize,
) -> Vec<&'a (String, String)> {
    if probes.len() <= most {
        return probes.iter().collect();
    }
    let start = usize::try_from(turn % probes.len() as u64).unwrap_or(0) * most % probes.len();
    let by_turn: BTreeSet<usize> = (0..most).map(|i| (start + i) % probes.len()).collect();
    probes
        .iter()
        .enumerate()
        .filter(|(i, (name, _))| by_turn.contains(i) || before.contains(name))
        .map(|(_, probe)| probe)
        .collect()
}

/// The status patch that sets the node's condition to what `silent` says, unless it says that
/// already.
fn condition(node: &Value, silent: &[String]) -> Option<Value> {
    let (status, reason, message) = if silent.is_empty() {
        ("True", "PodsAnswer", "other nodes' pods answer".to_owned())
    } else {
        ("False", "PodsDontAnswer", said(silent))
    };
    let conditions = node["status"]["conditions"].as_array();
    let now = conditions
        .into_iter()
        .flatten()
        .find(|c| c["type"] == CONDITION);
    if now.is_some_and(|now| now["status"] == status && now["message"] == message.as_str()) {
        return None;
    }
    let at = time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()?;
    Some(json!({ "status": { "conditions": [{
        "type": CONDITION,
        "status": status,
        "reason": reason,
        "message": message,
        "lastHeartbeatTime": at,
        "lastTransitionTime": at,
    }]}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(name: &str) -> (String, String) {
        (name.to_owned(), format!("10.244.0.{}", name.len()))
    }

    #[test]
    fn each_other_ready_node_has_one_probe_whether_the_probe_is_ready_or_not() {
        let endpoints = json!({ "subsets": [{
            "addresses": [
                { "ip": "10.244.1.5", "nodeName": "cp2" },
                { "ip": "10.244.0.7", "nodeName": "cp1" },
            ],
            "notReadyAddresses": [
                { "ip": "10.244.3.9", "nodeName": "w1" },
                { "ip": "10.244.3.10", "nodeName": "w1" },
                { "ip": "10.244.9.9" },
                { "ip": "10.244.4.2", "nodeName": "cp3" },
            ],
        }]});
        let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(n, a)| ((*n).to_owned(), (*a).to_owned()))
                .collect()
        };
        let items = ["cp1", "cp2", "w1"].map(|name| {
            json!({
                "metadata": { "name": name },
                "status": { "conditions": [{ "type": "Ready", "status": "True" }] },
            })
        });
        let ready = ready(&json!({ "items": items }));
        assert_eq!(
            probes(&endpoints, "cp1", &ready),
            pairs(&[("cp2", "10.244.1.5"), ("w1", "10.244.3.9")])
        );
        assert!(probes(&json!({}), "cp1", &ready).is_empty());
        assert!(probes(&endpoints, "cp1", &BTreeSet::new()).is_empty());
    }

    #[test]
    fn a_few_probes_a_turn_and_always_those_that_didnt_answer() {
        let few: Vec<_> = ["a", "b", "c"].map(probe).into();
        assert_eq!(chosen(&few, &BTreeSet::new(), 7, 8).len(), 3);

        let many: Vec<_> = ["a", "b", "c", "d", "e"].map(probe).into();
        let names = |turn, before: &[&str]| -> Vec<String> {
            let before = before.iter().map(|b| (*b).to_owned()).collect();
            chosen(&many, &before, turn, 2)
                .into_iter()
                .map(|(name, _)| name.clone())
                .collect()
        };
        assert_eq!(names(0, &[]), ["a", "b"]);
        assert_eq!(names(1, &[]), ["c", "d"]);
        assert_eq!(names(2, &[]), ["a", "e"]);
        assert_eq!(names(0, &["d"]), ["a", "b", "d"]);
    }

    #[test]
    fn the_condition_changes_only_when_what_answers_does() {
        let node = |status: &str, message: &str| {
            json!({ "status": { "conditions": [
                { "type": "Ready", "status": "True" },
                { "type": CONDITION, "status": status, "message": message },
            ]}})
        };
        let silent = ["w1".to_owned(), "w2".to_owned()];
        assert_eq!(said(&silent), "pods on w1 and w2 don't answer");
        assert!(condition(&node("False", &said(&silent)), &silent).is_none());
        assert!(condition(&node("True", "other nodes' pods answer"), &[]).is_none());

        let patch = condition(&node("True", "other nodes' pods answer"), &silent).unwrap();
        let set = &patch["status"]["conditions"][0];
        assert_eq!(set["status"], "False");
        assert_eq!(set["message"], "pods on w1 and w2 don't answer");
        let patch = condition(&json!({}), &[]).unwrap();
        assert_eq!(patch["status"]["conditions"][0]["status"], "True");
    }
}
