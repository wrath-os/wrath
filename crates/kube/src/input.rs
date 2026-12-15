//! What the module gives every command, in the JSON file `WRATH_INPUT` names.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Input {
    /// Which command this is, such as `prepare`.
    pub verb: String,
    /// The cluster's name, as the configuration says it.
    pub cluster: String,
    /// Whether the configuration makes this machine a control plane.
    pub control_plane: bool,
    /// The control planes the configuration lists, by name, each with its address. Empty for a
    /// machine that's given its cluster while it runs.
    #[serde(default)]
    pub control_planes: BTreeMap<String, String>,
    /// Whether it's given its cluster while it runs, rather than by its configuration.
    pub assignable: bool,
    /// The networks the node's address is in.
    #[serde(default)]
    pub node_networks: Vec<String>,
    /// The API's address among services', which its certificate names.
    pub api_address: String,
    /// The address people reach the API at, if the configuration gives one.
    #[serde(default)]
    pub endpoint: String,
    /// Where this node's balancer listens for its parts, such as `127.0.0.1:7445`.
    pub balancer: String,
}

impl Input {
    pub fn read(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
}
