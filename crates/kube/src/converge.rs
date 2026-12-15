//! Gets a node ready to start, and keeps it so: from its record and the cluster's keys, the files
//! its parts read and the certificates a control plane makes for them. It writes only what
//! changed, and with `restart`, starts again the units that read it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use time::OffsetDateTime;
use wrath_whole::replace;

use crate::input::Input;
use crate::paths::{KUBELET_KUBECONFIG, Layout, PKI, RUN};
use crate::pki::{Authority, Usage, Wanted, begins, certificate};
use crate::record::{Lock, Membership, Source};
use crate::system::{hostname, output, restart};

/// The unit of a node's balancer, which reaches the control planes for its parts.
const BALANCER_UNIT: &str = "kubernetes-api.service";

/// The secrets a node whose configuration names its cluster has: every node's, and the cluster's
/// keys for a control plane.
const NODE: &str = "kubernetes-node";
const CONTROL_PLANE: &str = "kubernetes-control-plane";

pub struct Options {
    /// Start again the units whose files changed.
    pub restart: bool,
    /// Ask the cluster which control planes it has first, for a node that was let in.
    pub follow: bool,
}

pub fn converge(input: &Input, options: &Options) -> Result<(), String> {
    let layout = Layout::system();
    let _lock = Lock::take(&layout)?;
    let Some(mut record) = record(&layout, input, &hostname()?, address_in)? else {
        return Ok(());
    };
    let following = options.follow && record.from == Source::Admission;
    if let Some(planes) = following.then(control_planes_now).flatten()
        && planes != record.control_planes
    {
        record.control_planes = planes;
        record.write(&layout.record())?;
    }
    let mut files = Files::default();
    write(&layout, input, &record, &mut files)?;
    restart_what_changed(&layout, files.units(record.controls()), options, restart)
}

/// The node's record: as its configuration says, or as it was let in, or none when it's in no
/// cluster yet. A worker whose configuration names its cluster finds its address with `address`.
fn record(
    layout: &Layout,
    input: &Input,
    name: &str,
    address: impl FnOnce(&[String]) -> Result<String, String>,
) -> Result<Option<Membership>, String> {
    let here = Membership::read(&layout.record())?;
    if input.assignable {
        let Some(record) = here else { return Ok(None) };
        if record.name != name {
            return Err(format!(
                "this machine is called `{name}` now, and the cluster let it in as `{}`; `wrath \
                 kube leave --force`, and join again",
                record.name
            ));
        }
        return Ok(Some(record));
    }
    let wanted: &[&str] = if input.control_plane {
        &[NODE, CONTROL_PLANE]
    } else {
        &[NODE]
    };
    for secret in wanted {
        if std::fs::metadata(layout.secret(secret)).map_or(true, |meta| meta.len() == 0) {
            return Err(format!(
                "the secret `{secret}` isn't here; `wrath secret generate` makes it"
            ));
        }
    }
    let address = if input.control_plane {
        input.control_planes.get(name).cloned().ok_or_else(|| {
            let listed: Vec<&str> = input.control_planes.keys().map(String::as_str).collect();
            format!(
                "this machine is called `{name}`, and `control_planes` lists {}",
                listed.join(", ")
            )
        })?
    } else {
        address(&input.node_networks)?
    };
    let ca = text_field(&secret_json(layout, NODE)?, "ca.crt", NODE)?;
    let record = Membership::from_configuration(input, name, &address, &ca);
    if here.as_ref() != Some(&record) {
        record.write(&layout.record())?;
    }
    Ok(Some(record))
}

/// The first address this machine has in one of `networks`, waiting a minute for one.
fn address_in(networks: &[String]) -> Result<String, String> {
    for _ in 0..60 {
        for network in networks {
            let args = [
                "-json", "-4", "address", "show", "to", network, "scope", "global",
            ];
            let links: Value = serde_json::from_str(&output("ip", &args)?).unwrap_or(Value::Null);
            let first = links
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|link| link["addr_info"].as_array().into_iter().flatten())
                .find_map(|address| address["local"].as_str());
            if let Some(address) = first {
                return Ok(address.to_owned());
            }
        }
        sleep(Duration::from_secs(1));
    }
    Err(format!(
        "no address here is in `node_networks`: {}",
        networks.join(", ")
    ))
}

/// The control planes the cluster has now, as it says to this node, if it answers.
fn control_planes_now() -> Option<BTreeMap<String, String>> {
    let kubeconfig = format!("--kubeconfig={KUBELET_KUBECONFIG}");
    let args = [
        "15",
        "kubectl",
        &kubeconfig,
        "get",
        "nodes",
        "-l",
        "node-role.kubernetes.io/control-plane",
        "-o",
        "json",
    ];
    let nodes: Value = serde_json::from_str(&output("timeout", &args).ok()?).ok()?;
    let planes = control_planes_in(&nodes);
    (!planes.is_empty()).then_some(planes)
}

/// Each node's name in a list of nodes, with its internal address.
fn control_planes_in(nodes: &Value) -> BTreeMap<String, String> {
    nodes["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| {
            let name = node["metadata"]["name"].as_str()?;
            let address = node["status"]["addresses"]
                .as_array()?
                .iter()
                .find(|address| address["type"] == "InternalIP")?["address"]
                .as_str()?;
            Some((name.to_owned(), address.to_owned()))
        })
        .collect()
}

fn write(
    layout: &Layout,
    input: &Input,
    record: &Membership,
    files: &mut Files,
) -> Result<(), String> {
    let run = layout.run();
    for dir in [&run, &layout.pki()] {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    files.put(run.join("ca.crt"), &record.ca)?;
    let env = format!("NODE_NAME={}\nNODE_IP={}\n", record.name, record.address);
    files.put(run.join("node.env"), &env)?;
    if !record.controls() {
        files.put(
            run.join("haproxy.cfg"),
            &balancer(layout, &record.control_planes)?,
        )?;
    }
    match record.from {
        Source::Admission => files.put(layout.kubelet_kubeconfig(), &kubelet(input))?,
        Source::Configuration => {
            let token = text_field(&secret_json(layout, NODE)?, "token", NODE)?;
            let config = kubeconfig(record, &input.balancer, json!({ "token": token }));
            files.put(run.join("join.kubeconfig"), &config)?;
        }
    }
    if !record.controls() {
        return Ok(());
    }

    wait_for_the_clock(&record.ca)?;
    let keys = match record.from {
        Source::Admission => read_json(&layout.keys())?,
        Source::Configuration => secret_json(layout, CONTROL_PLANE)?,
    };
    let Value::Object(entries) = &keys else {
        return Err("the cluster's keys aren't what `wrath kube create` makes".to_owned());
    };
    for (file, value) in entries.iter().filter(|(file, _)| file.contains('.')) {
        if let Some(text) = value.as_str() {
            files.put(run.join(file), text)?;
        }
    }
    if record.from == Source::Configuration {
        let token = text_field(&keys, "token", CONTROL_PLANE)?;
        let line = format!("{token},system:bootstrap:wrath,wrath,\"system:bootstrappers\"\n");
        files.put(run.join("tokens.csv"), &line)?;
    }
    let encryption = text_field(&keys, "encryption", CONTROL_PLANE)?;
    files.put(run.join("encryption.json"), &encryption_config(&encryption))?;
    certificates(layout, input, record, &keys, files)?;
    for user in ["kube-controller-manager", "kube-scheduler", "admin"] {
        let crt = read_text(&layout.pki().join(format!("{user}.crt")))?;
        let key = read_text(&layout.pki().join(format!("{user}.key")))?;
        let fields = json!({
            "client-certificate-data": base64(crt.as_bytes()),
            "client-key-data": base64(key.as_bytes()),
        });
        let config = kubeconfig(record, "127.0.0.1:6443", fields);
        files.put(run.join(format!("{user}.kubeconfig")), &config)?;
    }
    files.put(run.join("etcdctl.env"), &etcdctl_env(record))
}

/// With a clock that's behind, certificates would end before the cluster began.
fn wait_for_the_clock(ca: &str) -> Result<(), String> {
    let began = begins(ca)?;
    if OffsetDateTime::now_utc() < began {
        println!(
            "waiting for the time: the clock says {}",
            OffsetDateTime::now_utc()
        );
    }
    while OffsetDateTime::now_utc() < began {
        sleep(Duration::from_secs(1));
    }
    Ok(())
}

fn certificates(
    layout: &Layout,
    input: &Input,
    record: &Membership,
    keys: &Value,
    files: &mut Files,
) -> Result<(), String> {
    let authority = |name: &str| -> Result<Authority, String> {
        let field = |part: &str| text_field(keys, &format!("{name}.{part}"), CONTROL_PLANE);
        Ok(Authority {
            crt: field("crt")?,
            key: field("key")?,
        })
    };
    let (ca, etcd, front) = (
        authority("ca")?,
        authority("etcd-ca")?,
        authority("front-proxy-ca")?,
    );
    let mut api_names: Vec<String> = [
        "kubernetes",
        "kubernetes.default",
        "kubernetes.default.svc",
        "kubernetes.default.svc.cluster.local",
        "localhost",
        &record.name,
        "127.0.0.1",
        &input.api_address,
        &record.address,
    ]
    .map(str::to_owned)
    .to_vec();
    let endpoint = input
        .endpoint
        .rsplit_once(':')
        .map_or(&*input.endpoint, |(host, _)| host);
    if !endpoint.is_empty() {
        api_names.push(endpoint.to_owned());
    }
    let etcd_names = [&*record.name, "localhost", "127.0.0.1", &record.address].map(str::to_owned);
    let admin = format!("wrath:{}", record.name);
    let made: [(&str, &Authority, Wanted); 8] = [
        ("api", &ca, Wanted::server("kube-apiserver", &api_names)),
        ("api-to-kubelet", &ca, Wanted::client("wrath:api-server")),
        ("api-to-etcd", &etcd, Wanted::client("kube-apiserver")),
        ("front-proxy", &front, Wanted::client("wrath:front-proxy")),
        (
            "etcd",
            &etcd,
            Wanted {
                usage: Usage::Both,
                ..Wanted::server(&record.name, &etcd_names)
            },
        ),
        (
            "kube-controller-manager",
            &ca,
            Wanted::client("system:kube-controller-manager"),
        ),
        (
            "kube-scheduler",
            &ca,
            Wanted::client("system:kube-scheduler"),
        ),
        // What this machine's own commands use. It's root's alone, who has the authority's key.
        (
            "admin",
            &ca,
            Wanted {
                organization: Some("system:masters"),
                ..Wanted::client(&admin)
            },
        ),
    ];
    let now = OffsetDateTime::now_utc();
    for (name, authority, wanted) in &made {
        if certificate(&layout.pki(), name, authority, wanted, now)? {
            println!("made the certificate for {name}");
            files.made.insert((*name).to_owned());
        }
    }
    Ok(())
}

/// Starts again the units whose files changed. Without `restart`, they wait for a run with it,
/// but for a worker's balancer when following: it reaches the cluster for everything else.
fn restart_what_changed(
    layout: &Layout,
    units: BTreeSet<String>,
    options: &Options,
    mut restart: impl FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    let pending = layout.run().join("changed");
    let mut waiting: BTreeSet<String> = read_text(&pending)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let now: Vec<String> = if options.restart {
        waiting.extend(units);
        std::mem::take(&mut waiting).into_iter().collect()
    } else {
        let (balancer, rest): (Vec<_>, Vec<_>) = units
            .into_iter()
            .partition(|unit| options.follow && unit == BALANCER_UNIT);
        waiting.extend(rest);
        balancer
    };
    for unit in &now {
        restart(unit)?;
    }
    if waiting.is_empty() {
        return match std::fs::remove_file(&pending) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(format!("{}: {e}", pending.display())),
            _ => Ok(()),
        };
    }
    let list: String = waiting.iter().map(|unit| format!("{unit}\n")).collect();
    Files::default().put(pending, &list)
}

/// A worker's balancer: the settings the module wrote, and a server for each control plane.
fn balancer(layout: &Layout, planes: &BTreeMap<String, String>) -> Result<String, String> {
    let mut config = read_text(&layout.balancer())?;
    for (name, address) in planes {
        config.push_str(&format!("    server {name} {address}:6443\n"));
    }
    Ok(config)
}

/// The kubelet's kubeconfig on a node that was let in, with the certificate it renews itself.
fn kubelet(input: &Input) -> String {
    let current = "/var/lib/kubelet/pki/kubelet-client-current.pem";
    pretty(&json!({
        "apiVersion": "v1",
        "kind": "Config",
        "current-context": input.cluster,
        "clusters": [{ "name": input.cluster, "cluster": {
            "server": format!("https://{}", input.balancer),
            "certificate-authority": format!("{RUN}/ca.crt"),
        }}],
        "users": [{ "name": "node", "user": {
            "client-certificate": current,
            "client-key": current,
        }}],
        "contexts": [{ "name": input.cluster, "context": {
            "cluster": input.cluster,
            "user": "node",
        }}],
    }))
}

/// A kubeconfig carrying all it needs for `server`, with the user's fields as given.
fn kubeconfig(record: &Membership, server: &str, user: Value) -> String {
    let cluster = &record.cluster;
    pretty(&json!({
        "apiVersion": "v1",
        "kind": "Config",
        "current-context": cluster,
        "clusters": [{ "name": cluster, "cluster": {
            "server": format!("https://{server}"),
            "certificate-authority-data": base64(record.ca.as_bytes()),
        }}],
        "users": [{ "name": "node", "user": user }],
        "contexts": [{ "name": cluster, "context": { "cluster": cluster, "user": "node" } }],
    }))
}

fn encryption_config(secret: &str) -> String {
    pretty(&json!({
        "apiVersion": "apiserver.config.k8s.io/v1",
        "kind": "EncryptionConfiguration",
        "resources": [{ "resources": ["secrets"], "providers": [
            { "secretbox": { "keys": [{ "name": "wrath", "secret": secret }] } },
            { "identity": {} },
        ]}],
    }))
}

/// What commands that call etcdctl source. etcd makes JOINED in one go when it's in a cluster;
/// what it makes before that may be from a try that failed, and says nothing. DIFFERS is beside
/// it, so it goes when the data does.
fn etcdctl_env(record: &Membership) -> String {
    let others: Vec<String> = record
        .control_planes
        .iter()
        .filter(|(name, _)| **name != record.name)
        .map(|(_, address)| format!("https://{address}:2379"))
        .collect();
    format!(
        "export ETCDCTL_CACERT={RUN}/etcd-ca.crt ETCDCTL_CERT={PKI}/etcd.crt \
         ETCDCTL_KEY={PKI}/etcd.key\n\
         export ETCDCTL_ENDPOINTS=https://127.0.0.1:2379 NODE_NAME={} NODE_IP={}\n\
         JOINED=/var/lib/etcd/member/wal DIFFERS=/var/lib/etcd/member/differs\n\
         ASSIGNED={}\n\
         OTHERS={}\n",
        record.name,
        record.address,
        if record.from == Source::Admission {
            "1"
        } else {
            ""
        },
        others.join(","),
    )
}

/// What was written, so only the units that read it start again.
#[derive(Default)]
struct Files {
    changed: BTreeSet<PathBuf>,
    /// The certificates made, by name.
    made: BTreeSet<String>,
}

impl Files {
    fn put(&mut self, path: PathBuf, text: &str) -> Result<(), String> {
        if std::fs::read_to_string(&path).is_ok_and(|was| was == text) {
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        replace(&path, text, 0o600).map_err(|e| format!("{}: {e}", path.display()))?;
        self.changed.insert(path);
        Ok(())
    }

    /// The units to start again for what changed. A control plane reaches its own API, whichever
    /// others there are, so only a worker's balancer follows the list.
    fn units(&self, controls: bool) -> BTreeSet<String> {
        let mut units: BTreeSet<String> = self
            .made
            .iter()
            .filter_map(|made| match made.as_str() {
                "api" | "api-to-kubelet" | "api-to-etcd" | "front-proxy" => {
                    Some("kube-apiserver.service".to_owned())
                }
                "etcd" | "kube-controller-manager" | "kube-scheduler" => {
                    Some(format!("{made}.service"))
                }
                _ => None,
            })
            .collect();
        if !controls
            && self
                .changed
                .iter()
                .any(|path| path.ends_with("haproxy.cfg"))
        {
            units.insert(BALANCER_UNIT.to_owned());
        }
        units
    }
}

fn secret_json(layout: &Layout, name: &str) -> Result<Value, String> {
    read_json(&layout.secret(name))
}

fn read_json(path: &Path) -> Result<Value, String> {
    serde_json::from_str(&read_text(path)?).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn text_field(value: &Value, field: &str, from: &str) -> Result<String, String> {
    value[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("`{from}` has no `{field}`"))
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).expect("JSON values serialize");
    text.push('\n');
    text
}

fn base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};

    use super::*;
    use crate::record::Part;

    fn authority(name: &str) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.not_before = OffsetDateTime::now_utc() - time::Duration::hours(1);
        (params.self_signed(&key).unwrap().pem(), key.serialize_pem())
    }

    fn input(control_plane: bool, assignable: bool) -> Input {
        serde_json::from_value(json!({
            "verb": "prepare",
            "cluster": "prod",
            "control_plane": control_plane,
            "control_planes": if assignable { json!({}) } else { json!({ "cp1": "10.0.0.1" }) },
            "assignable": assignable,
            "node_networks": ["10.0.0.0/24"],
            "api_address": "10.96.0.1",
            "balancer": "127.0.0.1:7445",
        }))
        .unwrap()
    }

    /// A machine whose configuration names the cluster, with the secrets it's given.
    fn declared(dir: &Path) -> Layout {
        let layout = Layout::under(dir);
        let (ca, ca_key) = authority("prod");
        let (etcd, etcd_key) = authority("prod etcd");
        let (front, front_key) = authority("prod front proxy");
        let keys = json!({
            "ca.crt": ca, "ca.key": ca_key, "etcd-ca.crt": etcd, "etcd-ca.key": etcd_key,
            "front-proxy-ca.crt": front, "front-proxy-ca.key": front_key,
            "service-accounts.key": "KEY", "service-accounts.pub": "PUB",
            "encryption": "SECRET", "token": "TOKEN",
        });
        let node = json!({ "ca.crt": ca, "token": "TOKEN" });
        std::fs::create_dir_all(layout.secret(NODE).parent().unwrap()).unwrap();
        std::fs::write(layout.secret(CONTROL_PLANE), keys.to_string()).unwrap();
        std::fs::write(layout.secret(NODE), node.to_string()).unwrap();
        std::fs::create_dir_all(layout.balancer().parent().unwrap()).unwrap();
        std::fs::write(layout.balancer(), "listen api\n").unwrap();
        layout
    }

    fn no_address(_: &[String]) -> Result<String, String> {
        Err("no address".into())
    }

    fn prepare(layout: &Layout, input: &Input, name: &str) -> Result<Files, String> {
        let address = |_: &[String]| Ok("10.0.0.9".to_owned());
        let record = record(layout, input, name, address)?.expect("in a cluster");
        let mut files = Files::default();
        write(layout, input, &record, &mut files)?;
        Ok(files)
    }

    #[test]
    fn a_declared_control_plane_has_its_record_files_and_certificates() {
        let dir = tempfile::tempdir().unwrap();
        let layout = declared(dir.path());
        let files = prepare(&layout, &input(true, false), "cp1").unwrap();
        let record = Membership::read(&layout.record()).unwrap().unwrap();
        assert_eq!(
            (record.from, record.part),
            (Source::Configuration, Part::ControlPlane)
        );
        assert_eq!(record.address, "10.0.0.1");
        let run = layout.run();
        let read = |file: &str| std::fs::read_to_string(run.join(file)).unwrap();
        assert_eq!(read("node.env"), "NODE_NAME=cp1\nNODE_IP=10.0.0.1\n");
        assert!(read("join.kubeconfig").contains("\"token\": \"TOKEN\""));
        assert!(read("tokens.csv").starts_with("TOKEN,system:bootstrap:wrath"));
        assert!(read("encryption.json").contains("\"secret\": \"SECRET\""));
        assert!(read("admin.kubeconfig").contains("client-certificate-data"));
        assert!(read("etcdctl.env").contains("ASSIGNED=\n"));
        assert!(
            !run.join("haproxy.cfg").exists(),
            "a control plane reaches its own API"
        );
        assert_eq!(files.made.len(), 8);
        assert_eq!(
            files.units(true).into_iter().collect::<Vec<_>>(),
            [
                "etcd.service",
                "kube-apiserver.service",
                "kube-controller-manager.service",
                "kube-scheduler.service"
            ]
        );
    }

    #[test]
    fn a_second_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let layout = declared(dir.path());
        prepare(&layout, &input(true, false), "cp1").unwrap();
        let again = prepare(&layout, &input(true, false), "cp1").unwrap();
        assert!(again.changed.is_empty() && again.made.is_empty());
    }

    #[test]
    fn a_declared_machine_has_to_be_listed_and_have_its_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let layout = declared(dir.path());
        let why = record(&layout, &input(true, false), "cp9", no_address).unwrap_err();
        assert_eq!(
            why,
            "this machine is called `cp9`, and `control_planes` lists cp1"
        );
        std::fs::write(layout.secret(CONTROL_PLANE), "").unwrap();
        let why = record(&layout, &input(true, false), "cp1", no_address).unwrap_err();
        assert!(
            why.starts_with("the secret `kubernetes-control-plane` isn't here"),
            "{why}"
        );
        let why = record(&layout, &input(false, false), "w1", no_address).unwrap_err();
        assert_eq!(why, "no address");
    }

    #[test]
    fn a_worker_let_in_reaches_its_control_planes_through_its_balancer() {
        let dir = tempfile::tempdir().unwrap();
        let layout = declared(dir.path());
        let (ca, _) = authority("prod");
        let admitted = Membership {
            cluster: "prod".into(),
            part: Part::Worker,
            name: "w1".into(),
            address: "10.0.0.21".into(),
            control_planes: [("cp1", "10.0.0.1"), ("cp2", "10.0.0.2")]
                .map(|(n, a)| (n.to_owned(), a.to_owned()))
                .into(),
            ca,
            from: Source::Admission,
            host: "ssh-ed25519 KEY".into(),
            by: "alice".into(),
            at: "2026-12-15T09:00:00Z".into(),
        };
        std::fs::create_dir_all(layout.record().parent().unwrap()).unwrap();
        admitted.write(&layout.record()).unwrap();
        let files = prepare(&layout, &input(false, true), "w1").unwrap();
        let balancer = std::fs::read_to_string(layout.run().join("haproxy.cfg")).unwrap();
        assert_eq!(
            balancer,
            "listen api\n    server cp1 10.0.0.1:6443\n    server cp2 10.0.0.2:6443\n"
        );
        let kubelet = std::fs::read_to_string(layout.kubelet_kubeconfig()).unwrap();
        assert!(kubelet.contains("https://127.0.0.1:7445") && kubelet.contains("client-current"));
        assert!(
            !layout.run().join("join.kubeconfig").exists(),
            "it has no token"
        );
        assert_eq!(
            files.units(false).into_iter().collect::<Vec<_>>(),
            [BALANCER_UNIT]
        );

        let why = record(&layout, &input(false, true), "w2", no_address).unwrap_err();
        assert!(why.starts_with("this machine is called `w2` now"), "{why}");
        std::fs::remove_file(layout.record()).unwrap();
        assert_eq!(
            record(&layout, &input(false, true), "w1", no_address).unwrap(),
            None
        );
    }

    #[test]
    fn what_changed_waits_for_a_restart_but_a_followed_balancer() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::under(dir.path());
        std::fs::create_dir_all(layout.run()).unwrap();
        let units = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        let mut restarted = Vec::new();
        let mut run = |changed: BTreeSet<String>, restart: bool, follow: bool| {
            let options = Options { restart, follow };
            restart_what_changed(&layout, changed, &options, |unit| {
                restarted.push(unit.to_owned());
                Ok(())
            })
            .unwrap();
        };
        run(units(&["kube-apiserver.service"]), false, false);
        run(units(&[BALANCER_UNIT, "etcd.service"]), false, true);
        run(units(&[]), true, false);
        assert_eq!(
            restarted,
            [BALANCER_UNIT, "etcd.service", "kube-apiserver.service"]
        );
        assert!(!layout.run().join("changed").exists());
    }

    #[test]
    fn control_planes_are_their_names_and_internal_addresses() {
        let nodes = json!({ "items": [
            { "metadata": { "name": "cp1" }, "status": { "addresses": [
                { "type": "Hostname", "address": "cp1" },
                { "type": "InternalIP", "address": "10.0.0.1" },
            ]}},
            { "metadata": { "name": "cp2" }, "status": {} },
        ]});
        assert_eq!(
            control_planes_in(&nodes),
            [("cp1".to_owned(), "10.0.0.1".to_owned())].into()
        );
    }
}
