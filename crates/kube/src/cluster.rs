//! The cluster as a node reaches it: its API through kubectl, etcd through etcdctl, and the list
//! of machines that were let in, which the API keeps.

use std::collections::BTreeMap;
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::paths::{KUBELET_KUBECONFIG, PKI, RUN};
use crate::record::Part;
use crate::system::run;

/// The cluster's API, as one user.
pub struct Api {
    kubeconfig: String,
    /// Another API server than the kubeconfig's.
    server: Option<String>,
}

impl Api {
    /// As this control plane's admin.
    pub fn admin() -> Self {
        Self {
            kubeconfig: format!("{RUN}/admin.kubeconfig"),
            server: None,
        }
    }

    /// As this node's kubelet.
    pub fn node() -> Self {
        Self {
            kubeconfig: KUBELET_KUBECONFIG.to_owned(),
            server: None,
        }
    }

    /// The same user, at the API server at `server`, such as `https://10.0.0.1:6443`.
    pub fn on(&self, server: &str) -> Self {
        Self {
            kubeconfig: self.kubeconfig.clone(),
            server: Some(server.to_owned()),
        }
    }

    /// `kubectl` as this user, waiting at most `seconds` for the API.
    fn command(&self, seconds: u32) -> Command {
        let mut command = Command::new("kubectl");
        command
            .env("KUBECONFIG", &self.kubeconfig)
            .arg(format!("--request-timeout={seconds}s"));
        if let Some(server) = &self.server {
            command.arg(format!("--server={server}"));
        }
        command
    }

    /// What `kubectl ARGS` prints, waiting at most `seconds` for the API.
    pub fn within(&self, seconds: u32, args: &[&str]) -> Result<String, String> {
        run(self.command(seconds).args(args), None)
    }

    pub fn kubectl(&self, args: &[&str]) -> Result<String, String> {
        self.within(15, args)
    }

    pub fn json(&self, args: &[&str]) -> Result<Value, String> {
        let args: Vec<&str> = args.iter().copied().chain(["-o", "json"]).collect();
        let text = self.kubectl(&args)?;
        serde_json::from_str(&text).map_err(|e| format!("kubectl said what isn't JSON: {e}"))
    }

    /// Replaces an object with `value`. It fails when someone else changed it since it was read,
    /// rather than undo what they did.
    pub fn replace(&self, value: &Value) -> Result<(), String> {
        let input = value.to_string();
        run(
            self.command(15).args(["replace", "-f", "-"]),
            Some(input.as_bytes()),
        )
        .map(drop)
    }

    /// Creates what `value` says, with `kubectl create -f - ARGS`.
    pub fn create(&self, value: &Value, args: &[&str]) -> Result<(), String> {
        let input = value.to_string();
        run(
            self.command(15).args(["create", "-f", "-"]).args(args),
            Some(input.as_bytes()),
        )
        .map(drop)
    }

    pub fn machines(&self) -> Result<Machines, String> {
        let map = self.json(&["-n", "kube-system", "get", "configmap", MACHINES])?;
        Ok(Machines { map })
    }
}

/// The ConfigMap that lists the machines let in, and those taken out again.
pub const MACHINES: &str = "wrath-machines";

/// A machine as the cluster wrote it down when it was let in. One taken out may have only `at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<Part>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub address: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by: String,
    pub at: String,
}

/// The machines the cluster let in, by name, as `machine.NAME`, and those taken out, as
/// `gone.NAME`, so their certificates aren't renewed.
pub struct Machines {
    map: Value,
}

impl Machines {
    fn entries(&self, prefix: &str) -> impl Iterator<Item = (&str, Entry)> {
        let data = self.map["data"].as_object().into_iter().flatten();
        data.filter_map(move |(key, value)| {
            let name = key.strip_prefix(prefix)?;
            Some((name, serde_json::from_str(value.as_str()?).ok()?))
        })
    }

    pub fn let_in(&self) -> impl Iterator<Item = (&str, Entry)> {
        self.entries("machine.")
    }

    fn named(&self, prefix: &str, name: &str) -> Option<Entry> {
        let text = self.map["data"][format!("{prefix}{name}")].as_str()?;
        serde_json::from_str(text).ok()
    }

    pub fn entry(&self, name: &str) -> Option<Entry> {
        self.named("machine.", name)
    }

    pub fn gone(&self) -> Vec<&str> {
        self.entries("gone.").map(|(name, _)| name).collect()
    }

    /// The host key `name` had, let in or taken out.
    pub fn host(&self, name: &str) -> Option<String> {
        let entry = self.entry(name).or_else(|| self.named("gone.", name));
        entry.map(|entry| entry.host)
    }

    /// The control planes let in, with their addresses.
    pub fn control_planes(&self) -> BTreeMap<String, String> {
        self.let_in()
            .filter(|(_, entry)| entry.part == Some(Part::ControlPlane))
            .map(|(name, entry)| (name.to_owned(), entry.address))
            .collect()
    }

    /// Writes `name` down as let in, and no longer gone.
    pub fn admit(&mut self, name: &str, entry: &Entry) {
        let data = self.data();
        data.remove(&format!("gone.{name}"));
        let text = serde_json::to_string(entry).expect("an entry serializes");
        data.insert(format!("machine.{name}"), Value::String(text));
    }

    /// Writes `name` down as gone, with the entry it had, or one of now when it has none and
    /// `always`. Says whether it changed anything.
    pub fn forget(&mut self, name: &str, always: Option<&str>) -> bool {
        let data = self.data();
        let entry = match data.remove(&format!("machine.{name}")) {
            Some(entry) => entry,
            None => match always {
                Some(at) => Value::String(format!("{{\"at\":\"{at}\"}}")),
                None => return false,
            },
        };
        data.insert(format!("gone.{name}"), entry);
        true
    }

    fn data(&mut self) -> &mut serde_json::Map<String, Value> {
        if !self.map["data"].is_object() {
            self.map["data"] = Value::Object(serde_json::Map::new());
        }
        self.map["data"].as_object_mut().expect("data is an object")
    }

    pub fn value(&self) -> &Value {
        &self.map
    }
}

/// etcd, as this control plane reaches it with its own certificate.
pub struct Etcd {
    endpoints: String,
    seconds: u32,
}

/// A member as etcd lists it. One that hasn't started has no name.
#[derive(Debug, Clone, Deserialize)]
pub struct Member {
    #[serde(rename = "ID")]
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "peerURLs", default)]
    pub peers: Vec<String>,
    #[serde(rename = "clientURLs", default)]
    pub clients: Vec<String>,
    #[serde(rename = "isLearner", default)]
    pub learner: bool,
}

impl Etcd {
    /// The member on this machine.
    pub fn here() -> Self {
        Self::at("https://127.0.0.1:2379")
    }

    /// The members at `endpoints`, separated by commas.
    pub fn at(endpoints: &str) -> Self {
        Self {
            endpoints: endpoints.to_owned(),
            seconds: 5,
        }
    }

    /// Waiting for an answer at most `seconds`.
    pub fn within(self, seconds: u32) -> Self {
        Self { seconds, ..self }
    }

    pub fn etcdctl(&self, args: &[&str]) -> Result<String, String> {
        let mut command = Command::new("etcdctl");
        command
            .env("ETCDCTL_CACERT", format!("{RUN}/etcd-ca.crt"))
            .env("ETCDCTL_CERT", format!("{PKI}/etcd.crt"))
            .env("ETCDCTL_KEY", format!("{PKI}/etcd.key"))
            .env("ETCDCTL_ENDPOINTS", &self.endpoints)
            .arg(format!("--command-timeout={}s", self.seconds))
            .args(args);
        run(&mut command, None)
    }

    pub fn json(&self, args: &[&str]) -> Result<Value, String> {
        let args: Vec<&str> = args.iter().copied().chain(["-w", "json"]).collect();
        let text = self.etcdctl(&args)?;
        serde_json::from_str(&text).map_err(|e| format!("etcdctl said what isn't JSON: {e}"))
    }

    /// The members, as most of them agree, or as the one asked knows them with `serializable`.
    pub fn members(&self, serializable: bool) -> Result<Vec<Member>, String> {
        let consistency = if serializable { "s" } else { "l" };
        let consistency = format!("--consistency={consistency}");
        let listed = self.json(&["member", "list", &consistency])?;
        serde_json::from_value(listed["members"].clone())
            .map_err(|e| format!("etcd's members aren't as etcdctl lists them: {e}"))
    }

    pub fn remove(&self, id: u64) -> Result<(), String> {
        self.etcdctl(&["member", "remove", &format!("{id:x}")])
            .map(drop)
    }

    pub fn promote(&self, id: u64) -> Result<(), String> {
        self.etcdctl(&["member", "promote", &format!("{id:x}")])
            .map(drop)
    }

    /// Whether every endpoint answers as healthy.
    pub fn healthy(&self) -> bool {
        self.etcdctl(&["endpoint", "health"]).is_ok()
    }

    pub fn add_learner(&self, name: &str, peer: &str) -> Result<(), String> {
        let peers = format!("--peer-urls={peer}");
        self.etcdctl(&["member", "add", name, "--learner", &peers])
            .map(drop)
    }
}
