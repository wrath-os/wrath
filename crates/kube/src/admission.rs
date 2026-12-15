//! How a machine gets into a cluster while it runs. It asks with `request`, which its host key
//! signs; a control plane checks that and lets it in with `admit`, signing a certificate for the
//! key the machine made; the machine then `join`s with what `admit` printed. `create` begins a new
//! cluster on a machine, which lets itself in.

use std::collections::BTreeMap;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use wrath_whole::replace;

use crate::cluster::{Api, Entry};
use crate::input::Input;
use crate::paths::Layout;
use crate::pki::{Authority, comes_from, issued_for, new_key, node_certificate, public_key};
use crate::record::{Lock, Membership, Part, Source};
use crate::system::{
    active, address_in, hostname, now_text, output, output_with, read_text, remove, retry,
    systemctl,
};

/// The key a machine's requests are signed with, by which a cluster knows it again.
const HOST_KEY: &str = "/etc/ssh/ssh_host_ed25519_key";
/// What signatures on requests are for, so no other signature of the host key passes for one.
const NAMESPACE: &str = "wrath-kubernetes";
/// Where etcd keeps what it has of a cluster.
pub const ETCD_JOINED: &str = "/var/lib/etcd/member/wal";

/// What a machine asks to be let in with.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub name: String,
    pub part: Part,
    pub address: String,
    /// The public half of the key its certificate is for.
    pub key: String,
    pub host: String,
    /// What the cluster's keys are encrypted to, for a control plane.
    #[serde(default)]
    pub seal: String,
    /// The Kubernetes version it runs.
    pub runs: String,
    /// What every node has to have the same.
    #[serde(default)]
    pub shares: serde_json::Map<String, Value>,
}

/// What a control plane answers a request with.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Answer {
    kind: String,
    cluster: String,
    part: Part,
    name: String,
    address: String,
    host: String,
    /// The control planes the machine reaches first.
    peers: BTreeMap<String, String>,
    by: String,
    at: String,
    ca: String,
    crt: String,
    /// The cluster's keys, encrypted to a control plane.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    keys: String,
}

/// Makes what this machine asks with, and the keys that stay here, and returns it as `kube
/// admit` takes it.
pub fn request(layout: &Layout, input: &Input) -> Result<(Request, String), String> {
    if let Some(record) = Membership::read(&layout.record())? {
        return Err(format!("this machine is in `{}` already", record.cluster));
    }
    // The key says who the machine is, also where SSH doesn't run. Installing one gives it the key
    // its configuration has; one that has none makes it here, once.
    let host = layout.host_key();
    if !full(&host) {
        let parent = host.parent().expect("the host key is in a directory");
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let path = host.to_string_lossy();
        output(
            "ssh-keygen",
            &["-q", "-t", "ed25519", "-N", "", "-C", "", "-f", &path],
        )
        .map_err(|_| format!("this machine has no host key at {HOST_KEY}, and can't make one"))?;
    }
    let name = hostname()?;
    if !machine_name(&name) {
        return Err(format!(
            "a hostname here has letters, digits and dashes only, unlike `{name}`"
        ));
    }
    let address = address_in(&input.node_networks, 1)?;
    let state = layout.state();
    std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    let (part, seal) = if input.control_plane {
        // What the cluster's keys are encrypted to on their way here.
        let age = layout.node_age();
        if !full(&age) {
            let new = age.with_extension("age.new");
            output("age-keygen", &["-o", &new.to_string_lossy()])?;
            wrath_whole::file(&new, &age).map_err(|e| format!("{}: {e}", age.display()))?;
        }
        let seal = output("age-keygen", &["-y", &age.to_string_lossy()])?;
        (Part::ControlPlane, seal.trim().to_owned())
    } else {
        (Part::Worker, String::new())
    };
    let key = layout.node_key();
    if !full(&key) {
        replace(&key, new_key()?, 0o600).map_err(|e| format!("{}: {e}", key.display()))?;
    }
    let host_public = output("ssh-keygen", &["-y", "-f", &host.to_string_lossy()])?;
    let request = Request {
        name,
        part,
        address,
        key: public_key(&read_text(&key)?)?,
        host: host_public
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" "),
        seal,
        runs: input.runs.clone(),
        shares: input.shares.clone(),
    };
    let text = serde_json::to_string(&request).expect("a request serializes") + "\n";
    let made = tempfile::tempdir().map_err(|e| format!("a temporary directory: {e}"))?;
    let file = made.path().join("request");
    replace(&file, &text, 0o600).map_err(|e| format!("{}: {e}", file.display()))?;
    let (host, file_text) = (host.to_string_lossy(), file.to_string_lossy());
    output(
        "ssh-keygen",
        &["-q", "-Y", "sign", "-f", &host, "-n", NAMESPACE, &file_text],
    )?;
    let signature = read_text(&made.path().join("request.sig"))?;
    let sent = json!({ "request": text, "signature": signature });
    Ok((request, BASE64.encode(sent.to_string())))
}

/// Checks what `request` printed on another machine, signs a certificate for that one name,
/// writes down in the cluster which machine it is, and returns what it joins with. With
/// `replace`, the name may have belonged to another machine.
pub fn admit(layout: &Layout, input: &Input, sent: &str, replace: bool) -> Result<String, String> {
    let Some(record) = Membership::read(&layout.record())? else {
        return Err("this machine is in no cluster".into());
    };
    if !Path::new(ETCD_JOINED).exists() {
        return Err("this control plane is in no cluster to let another machine in".into());
    }
    let (request, text, signature) = opened(sent)?;
    let bad = || "that isn't what `wrath kube request` prints".to_owned();
    let name = &request.name;
    if !machine_name(name) {
        return Err(format!("`{name}` isn't a machine's name"));
    }
    let address = &request.address;
    if !dotted(address) {
        return Err(format!("`{address}` isn't an address"));
    }
    let key = request
        .host
        .strip_prefix("ssh-ed25519 ")
        .unwrap_or_default();
    let base64ish = |c: char| c.is_ascii_alphanumeric() || "+/=".contains(c);
    if key.is_empty() || !key.chars().all(base64ish) || minor(&request.runs).is_none() {
        return Err(bad());
    }
    let admits = if input.admits == "control-plane" {
        Part::ControlPlane
    } else {
        Part::Worker
    };
    match (request.part, admits) {
        (Part::Worker, Part::Worker) => {}
        (Part::ControlPlane, Part::ControlPlane) if request.seal.starts_with("age1") => {}
        (Part::ControlPlane, Part::ControlPlane) => return Err(bad()),
        (Part::ControlPlane, Part::Worker) => {
            return Err(format!(
                "{name} is a control plane, which `kube admit-control-plane` lets in"
            ));
        }
        (Part::Worker, Part::ControlPlane) => {
            return Err(format!("{name} is a worker, which `kube admit` lets in"));
        }
    }
    verify(&request.host, &text, &signature)
        .map_err(|_| "the request isn't signed by the host key it names".to_owned())?;

    // What every node has to have the same, as units and firewalls are made from it.
    let differs = differences(&input.shares, &request.shares);
    if !differs.is_empty() {
        return Err(format!(
            "{name} isn't set up as this cluster's nodes are: {differs}"
        ));
    }
    let (runs, acts) = (
        minor(&request.runs).ok_or_else(bad)?,
        minor(&input.runs).ok_or_else(bad)?,
    );
    if runs > acts {
        return Err(format!(
            "{name} has Kubernetes {}, newer than the cluster's {}",
            request.runs, input.runs
        ));
    }
    if runs + 3 < acts {
        return Err(format!(
            "{name} has Kubernetes {}, too old for {}",
            request.runs, input.runs
        ));
    }

    // Also while it hasn't joined yet, or is away: its name would be good for what it runs.
    let plane = || {
        format!(
            "{name} is one of the cluster's control planes; `wrath kube forget {name}` takes it \
                 out first"
        )
    };
    if record.control_planes.contains_key(name) {
        return Err(plane());
    }
    let api = Api::admin();
    let nodes = api
        .json(&["get", "nodes"])
        .map_err(|_| "the cluster's API doesn't answer here")?;
    // A cluster that was just made has no list for a moment.
    let mut machines = retry(60, || api.machines())
        .map_err(|why| format!("the cluster has nowhere to write machines down: {why}"))?;
    // One that was let in a moment ago may not be in that list yet.
    if machines
        .entry(name)
        .is_some_and(|entry| entry.part == Some(Part::ControlPlane))
    {
        return Err(plane());
    }
    let known = machines.host(name);
    let items = nodes["items"].as_array().cloned().unwrap_or_default();
    let there = items.iter().any(|node| node["metadata"]["name"] == **name);
    match known {
        None if there => {
            return Err(format!(
                "the cluster has a {name} already, which its configuration put there"
            ));
        }
        Some(host) if host != request.host && !replace => {
            return Err(format!(
                "{name} was another machine, with another host key; `--replace` gives this one \
                 its name"
            ));
        }
        _ => {}
    }
    let at_nodes = items.iter().flat_map(|node| {
        let addresses = node["status"]["addresses"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let name = node["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        addresses
            .into_iter()
            .filter_map(move |a| Some((name.clone(), a["address"].as_str()?.to_owned())))
    });
    let at_machines = machines
        .let_in()
        .map(|(n, entry)| (n.to_owned(), entry.address));
    let at_planes = record.control_planes.clone().into_iter();
    if let Some((other, _)) = at_nodes
        .chain(at_machines)
        .chain(at_planes)
        .find(|(other, at)| at == address && other != name)
    {
        return Err(format!("{other} has the address {address} already"));
    }

    let run = layout.run();
    let authority = Authority {
        crt: read_text(&run.join("ca.crt"))?,
        key: read_text(&run.join("ca.key"))?,
    };
    let crt = node_certificate(name, &request.key, &authority, OffsetDateTime::now_utc())?;
    let keys = match request.part {
        Part::Worker => String::new(),
        Part::ControlPlane => {
            let keys = std::fs::read(layout.keys())
                .map_err(|e| format!("{}: {e}", layout.keys().display()))?;
            BASE64.encode(output_with("age", &["-a", "-r", &request.seal], &keys)?)
        }
    };
    // The control planes here are up to half a minute behind; those let in since are written down.
    let mut peers = record.control_planes.clone();
    peers.extend(machines.control_planes());
    let by = caller();
    let entry = Entry {
        part: Some(request.part),
        address: address.clone(),
        host: request.host.clone(),
        by: by.clone(),
        at: now_text(),
    };
    machines.admit(name, &entry);
    api.replace(machines.value())
        .map_err(|_| format!("writing {name} down failed; try again"))?;
    let answer = Answer {
        kind: "kubernetes".into(),
        cluster: record.cluster,
        part: request.part,
        name: name.clone(),
        address: address.clone(),
        host: request.host,
        peers,
        by,
        at: entry.at,
        ca: authority.crt,
        crt,
        keys,
    };
    Ok(BASE64.encode(serde_json::to_string(&answer).expect("an answer serializes")))
}

/// Joins the cluster that answered this machine's request, and waits until it has this node, and
/// for a control plane, until its etcd has a vote.
pub fn join(layout: &Layout, input: &Input, sent: &str) -> Result<String, String> {
    let bad = || "that isn't what `wrath kube admit` prints".to_owned();
    let decoded = BASE64.decode(sent.trim()).map_err(|_| bad())?;
    let answer: Answer = serde_json::from_slice(&decoded).map_err(|_| bad())?;
    let joined = enter(layout, input, &answer, false)?;
    let node = Api::node();
    retry(150, || node.within(5, &["get", "node", &answer.name])).map_err(|why| {
        format!(
            "the cluster doesn't have {} yet: {why}; `journalctl -u kubelet` may say why",
            answer.name
        )
    })?;
    if answer.part == Part::ControlPlane {
        retry(300, || {
            active("etcd-promote.service").then_some(()).ok_or(())
        })
        .map_err(|()| {
            format!(
                "etcd on {} has no vote yet; `journalctl -u etcd` may say why",
                answer.name
            )
        })?;
    }
    Ok(joined)
}

/// Takes `answer` for this machine's own: checks it, keeps the keys it brings and the record of
/// the cluster, and starts the node. With `created`, the answer is this machine's own.
fn enter(layout: &Layout, input: &Input, answer: &Answer, created: bool) -> Result<String, String> {
    let bad = || "that isn't what `wrath kube admit` prints".to_owned();
    if let Some(record) = Membership::read(&layout.record())? {
        return Err(format!("this machine is in `{}` already", record.cluster));
    }
    let key_path = layout.node_key();
    if !full(&key_path) {
        return Err("this machine hasn't asked yet, with `wrath kube request`".into());
    }
    let part = if input.control_plane {
        Part::ControlPlane
    } else {
        Part::Worker
    };
    let peers_good = answer
        .peers
        .iter()
        .all(|(name, address)| machine_name(name) && dotted(address));
    if answer.kind != "kubernetes" || answer.part != part || answer.peers.is_empty() || !peers_good
    {
        return Err(bad());
    }
    let key = read_text(&key_path)?;
    if !comes_from(&answer.crt, &answer.ca) {
        return Err(bad());
    }
    if !issued_for(&answer.crt, &answer.ca, &key) {
        return Err(
            "that answer was made for another machine, or for an older request of this one".into(),
        );
    }
    if part == Part::ControlPlane && !created {
        let sealed = BASE64.decode(&answer.keys);
        let keys = sealed.ok().and_then(|sealed| {
            output_with(
                "age",
                &["-d", "-i", &layout.node_age().to_string_lossy()],
                &sealed,
            )
            .ok()
        });
        let keys =
            keys.ok_or("the cluster's keys in that answer aren't encrypted to this machine")?;
        let parsed: Value = serde_json::from_str(&keys).map_err(|_| bad())?;
        if parsed["ca.crt"].as_str() != Some(&answer.ca) {
            return Err(bad());
        }
        replace(&layout.keys(), &keys, 0o600)
            .map_err(|e| format!("{}: {e}", layout.keys().display()))?;
    }

    let lock = Lock::take(layout)?;
    // As the kubelet keeps it, so it renews this one as it would its own.
    let pki = layout.kubelet_pki();
    std::fs::create_dir_all(&pki).map_err(|e| format!("{}: {e}", pki.display()))?;
    let joined = pki.join("kubelet-client-joined.pem");
    replace(&joined, format!("{}{key}", answer.crt), 0o600)
        .map_err(|e| format!("{}: {e}", joined.display()))?;
    let current = pki.join("kubelet-client-current.pem");
    wrath_whole::link(Path::new("kubelet-client-joined.pem"), &current)
        .map_err(|e| format!("{}: {e}", current.display()))?;
    let record = Membership {
        cluster: answer.cluster.clone(),
        part,
        name: answer.name.clone(),
        address: answer.address.clone(),
        control_planes: answer.peers.clone(),
        ca: answer.ca.clone(),
        from: Source::Admission,
        host: answer.host.clone(),
        by: answer.by.clone(),
        at: answer.at.clone(),
    };
    record.write(&layout.record())?;
    for path in [layout.node_key(), layout.node_age()] {
        remove(&path)?;
    }
    drop(lock);
    // It runs `kube prepare`, which takes the lock.
    systemctl("start", &["kubernetes.service"])?;
    Ok(format!("{} joined {}", answer.name, answer.cluster))
}

/// Begins a new cluster on this machine, and returns its keys encrypted to `people`, for the day
/// every control plane is gone. With `sealed`, it has the keys of a cluster that's lost.
pub fn create(
    layout: &Layout,
    input: &Input,
    cluster: &str,
    people: &[String],
    sealed: Option<&str>,
) -> Result<String, String> {
    if cluster.starts_with('-')
        || !cluster
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err("a cluster's name has lowercase letters, digits and dashes".into());
    }
    // Says so when it's in a cluster already, and makes what the rest starts from.
    let (request, _) = request(layout, input)?;
    if Path::new(ETCD_JOINED).exists() {
        return Err("etcd here has a cluster's data already, in /var/lib/etcd".into());
    }
    let keys: Value = match sealed {
        Some(sealed) => {
            let opened = BASE64
                .decode(sealed.trim())
                .ok()
                .and_then(|sealed| {
                    let age = layout.node_age();
                    output_with("age", &["-d", "-i", &age.to_string_lossy()], &sealed).ok()
                })
                .ok_or("those keys aren't encrypted to this machine")?;
            serde_json::from_str(&opened).map_err(|_| "those aren't a cluster's keys")?
        }
        None => {
            eprintln!("making {cluster}'s keys");
            let mut keys = crate::keys::make(cluster)?;
            // Its machines each have a certificate, so there's no token that lets any machine in.
            keys.as_object_mut()
                .expect("keys are an object")
                .remove("token");
            keys
        }
    };
    if !["ca.crt", "ca.key", "etcd-ca.key", "encryption"]
        .iter()
        .all(|k| keys[k].is_string())
    {
        return Err("those aren't a cluster's keys".into());
    }
    let text = serde_json::to_string_pretty(&keys).expect("JSON values serialize") + "\n";
    let copy = if people.is_empty() {
        String::new()
    } else {
        let args: Vec<&str> = ["-a"]
            .into_iter()
            .chain(people.iter().flat_map(|p| ["-r", p.as_str()]))
            .collect();
        output_with("age", &args, text.as_bytes())
            .map_err(|why| format!("the keys can't be encrypted to them: {why}"))?
    };
    let authority = Authority {
        crt: keys["ca.crt"].as_str().unwrap_or_default().to_owned(),
        key: keys["ca.key"].as_str().unwrap_or_default().to_owned(),
    };
    let crt = node_certificate(
        &request.name,
        &request.key,
        &authority,
        OffsetDateTime::now_utc(),
    )?;
    let answer = Answer {
        kind: "kubernetes".into(),
        cluster: cluster.to_owned(),
        part: Part::ControlPlane,
        name: request.name.clone(),
        address: request.address.clone(),
        host: request.host,
        peers: [(request.name.clone(), request.address)].into(),
        by: caller(),
        at: now_text(),
        ca: authority.crt,
        crt,
        keys: String::new(),
    };
    replace(&layout.keys(), &text, 0o600)
        .map_err(|e| format!("{}: {e}", layout.keys().display()))?;
    eprintln!("{}", enter(layout, input, &answer, true)?);
    eprintln!(
        "{cluster} has its keys on {}; `wrath kube bootstrap` there starts it",
        request.name
    );
    Ok(copy)
}

/// What `request` printed, opened: the request, its text as signed, and the signature.
fn opened(sent: &str) -> Result<(Request, String, String), String> {
    let bad = || "that isn't what `wrath kube request` prints".to_owned();
    let decoded = BASE64.decode(sent.trim()).map_err(|_| bad())?;
    let sent: Value = serde_json::from_slice(&decoded).map_err(|_| bad())?;
    let (Some(text), Some(signature)) = (sent["request"].as_str(), sent["signature"].as_str())
    else {
        return Err(bad());
    };
    let request = serde_json::from_str(text).map_err(|_| bad())?;
    Ok((request, text.to_owned(), signature.to_owned()))
}

/// Whether the host key `host` made `signature` of `text`, for requests.
fn verify(host: &str, text: &str, signature: &str) -> Result<(), String> {
    let made = tempfile::tempdir().map_err(|e| format!("a temporary directory: {e}"))?;
    let (signers, sig) = (made.path().join("signers"), made.path().join("signature"));
    replace(&signers, format!("machine {host}\n"), 0o600).map_err(|e| e.to_string())?;
    replace(&sig, signature, 0o600).map_err(|e| e.to_string())?;
    let (signers, sig) = (signers.to_string_lossy(), sig.to_string_lossy());
    let args = [
        "-q", "-Y", "verify", "-f", &signers, "-I", "machine", "-n", NAMESPACE, "-s", &sig,
    ];
    output_with("ssh-keygen", &args, text.as_bytes()).map(drop)
}

/// How `there` differs from `here`, a line for each setting.
fn differences(
    here: &serde_json::Map<String, Value>,
    there: &serde_json::Map<String, Value>,
) -> String {
    let said = |value: Option<&Value>| match value {
        None | Some(Value::Null) => "unset".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    here.iter()
        .filter(|(key, value)| there.get(*key) != Some(value))
        .map(|(key, value)| {
            format!(
                "`{key}` is {} there and {} in the cluster",
                said(there.get(key)),
                said(Some(value))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The minor version in `1.NN`.
fn minor(version: &str) -> Option<u32> {
    let minor = version.strip_prefix("1.")?;
    (minor.len() == 2 && minor.chars().all(|c| c.is_ascii_digit())).then(|| minor.parse().ok())?
}

/// Digits and dots, as an address of a node is.
fn dotted(address: &str) -> bool {
    !address.is_empty() && address.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// Letters, digits and dashes, not first.
pub fn machine_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Who runs this, as the agent says, or root.
fn caller() -> String {
    std::env::var("WRATH_CALLER")
        .ok()
        .filter(|who| !who.is_empty())
        .unwrap_or("root".into())
}

fn full(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_that_differ_each_say_how() {
        let here =
            json!({ "network": "flannel", "tunnel": "wireguard", "pod_cidr": "10.42.0.0/16" });
        let there = json!({ "network": "cilium", "pod_cidr": "10.42.0.0/16" });
        let (Value::Object(here), Value::Object(there)) = (here, there) else {
            unreachable!()
        };
        assert_eq!(
            differences(&here, &there),
            "`network` is cilium there and flannel in the cluster\n\
             `tunnel` is unset there and wireguard in the cluster"
        );
        assert_eq!(differences(&here, &here), "");
    }

    #[test]
    fn versions_are_one_and_two_digits() {
        assert_eq!(minor("1.37"), Some(37));
        assert_eq!(minor("1.7"), None);
        assert_eq!(minor("2.37"), None);
        assert_eq!(minor("1.3x"), None);
    }

    #[test]
    fn names_are_letters_digits_and_dashes() {
        assert!(machine_name("cp-1"));
        assert!(!machine_name("-cp"));
        assert!(!machine_name("CP"));
        assert!(!machine_name(""));
        assert!(!machine_name("a.b"));
    }

    #[test]
    fn an_answer_for_another_key_is_told_apart_from_one_that_is_bad() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::under(dir.path());
        let now = OffsetDateTime::now_utc();
        let ca = crate::pki::authority("prod", now).unwrap();
        let mine = new_key().unwrap();
        let other = new_key().unwrap();
        let crt = node_certificate("w1", &public_key(&other).unwrap(), &ca, now).unwrap();
        std::fs::create_dir_all(layout.state()).unwrap();
        std::fs::write(layout.node_key(), &mine).unwrap();
        let input: Input = serde_json::from_value(json!({
            "verb": "join", "cluster": "prod", "control_plane": false, "assignable": true,
            "api_address": "10.96.0.1", "balancer": "127.0.0.1:7445", "runs": "1.37",
        }))
        .unwrap();
        let answer = Answer {
            kind: "kubernetes".into(),
            cluster: "prod".into(),
            part: Part::Worker,
            name: "w1".into(),
            address: "10.0.0.21".into(),
            host: "ssh-ed25519 KEY".into(),
            peers: [("cp1".to_owned(), "10.0.0.1".to_owned())].into(),
            by: "root".into(),
            at: now_text(),
            ca: ca.crt.clone(),
            crt,
            keys: String::new(),
        };
        let why = enter(&layout, &input, &answer, true).unwrap_err();
        assert!(
            why.starts_with("that answer was made for another machine"),
            "{why}"
        );
        let foreign = crate::pki::authority("other", now).unwrap();
        let why = enter(
            &layout,
            &input,
            &Answer {
                ca: foreign.crt,
                ..answer.clone()
            },
            true,
        );
        assert_eq!(
            why.unwrap_err(),
            "that isn't what `wrath kube admit` prints"
        );
        let why = enter(
            &layout,
            &input,
            &Answer {
                part: Part::ControlPlane,
                ..answer
            },
            true,
        );
        assert_eq!(
            why.unwrap_err(),
            "that isn't what `wrath kube admit` prints"
        );
    }
}
