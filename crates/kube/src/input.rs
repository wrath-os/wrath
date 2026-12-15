//! What the module gives every command, in the JSON file `WRATH_INPUT` names.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::system::read_text;

#[derive(Debug, Clone, Deserialize)]
pub struct Input {
    /// Which command this is, such as `prepare`.
    pub verb: String,
    /// The cluster's name, as the configuration says it.
    pub cluster: String,
    /// Whether the configuration makes this machine a control plane.
    #[serde(default)]
    pub control_plane: bool,
    /// The control planes the configuration lists, by name, each with its address. Empty for a
    /// machine that's given its cluster while it runs.
    #[serde(default)]
    pub control_planes: BTreeMap<String, String>,
    /// Whether it's given its cluster while it runs, rather than by its configuration.
    #[serde(default)]
    pub assignable: bool,
    /// The networks the node's address is in.
    #[serde(default)]
    pub node_networks: Vec<String>,
    /// The API's address among services', which its certificate names.
    #[serde(default)]
    pub api_address: String,
    /// The address people reach the API at, if the configuration gives one.
    #[serde(default)]
    pub endpoint: String,
    /// The Kubernetes version the cluster runs, such as `1.37`.
    #[serde(default)]
    pub runs: String,
    /// What every node has to have the same, as units and firewalls are made from it.
    #[serde(default)]
    pub shares: serde_json::Map<String, serde_json::Value>,
    /// The Kubernetes version the configuration says, and the one before it control planes act
    /// as, if they can still go back to it.
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub behave_as: String,
    /// How many workers upgrade at once, and how many of them may fail.
    #[serde(default)]
    pub upgrades: Limits,
    /// What `kube admit` lets in here: `worker`, or `control-plane`.
    #[serde(default)]
    pub admits: String,
    /// Where this node's balancer listens for its parts, such as `127.0.0.1:7445`.
    #[serde(default)]
    pub balancer: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Limits {
    pub workers: u32,
    pub failed: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            workers: 1,
            failed: 0,
        }
    }
}

impl Input {
    pub fn read(path: &Path) -> Result<Self, String> {
        serde_json::from_str(&read_text(path)?).map_err(|e| format!("{}: {e}", path.display()))
    }
}
