//! What a node is part of: one record, whichever way it got into its cluster, and the lock every
//! command takes before it reads or changes the node.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use wrath_whole::{draft, replace};

use crate::input::Input;
use crate::paths::Layout;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Part {
    ControlPlane,
    Worker,
}

impl Part {
    /// The part the configuration gives this node.
    pub fn of(input: &Input) -> Self {
        if input.control_plane {
            Self::ControlPlane
        } else {
            Self::Worker
        }
    }
}

/// Where a node's record came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// Its configuration names the cluster. The record is written again at every start.
    Configuration,
    /// A control plane let it in, while it ran.
    Admission,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    pub cluster: String,
    pub part: Part,
    pub name: String,
    pub address: String,
    /// Where to reach the API first, by name. A node let in keeps it current from the cluster.
    pub control_planes: BTreeMap<String, String>,
    /// The cluster's certificate authority.
    pub ca: String,
    pub from: Source,
    /// The host key it was let in with, by which the cluster knows it when it's installed again.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// Who let it in, and when. Empty for a node whose configuration names the cluster.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub at: String,
}

impl Membership {
    /// The record a node whose configuration names its cluster has, at `address`, with the
    /// authority's certificate `ca`.
    pub fn from_configuration(input: &Input, name: &str, address: &str, ca: &str) -> Self {
        Self {
            cluster: input.cluster.clone(),
            part: Part::of(input),
            name: name.to_owned(),
            address: address.to_owned(),
            control_planes: input.control_planes.clone(),
            ca: ca.to_owned(),
            from: Source::Configuration,
            host: String::new(),
            by: String::new(),
            at: String::new(),
        }
    }

    pub fn controls(&self) -> bool {
        self.part == Part::ControlPlane
    }

    /// The record kept at `path`, if this node is in a cluster.
    pub fn read(path: &Path) -> Result<Option<Self>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The record kept at `path`, if this node is a control plane in a cluster.
    pub fn read_control_plane(path: &Path) -> Result<Self, String> {
        Self::read(path)?
            .filter(Self::controls)
            .ok_or_else(|| "this machine is in no cluster".into())
    }

    pub fn write(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let mut text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        text.push('\n');
        replace(path, text, 0o600).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Held while a command reads or changes the node, so no two write beside each other.
pub struct Lock(#[allow(dead_code, reason = "held for its lock, released when dropped")] File);

impl Lock {
    pub fn take(layout: &Layout) -> Result<Self, String> {
        let path = layout.lock();
        let at = |e: std::io::Error| format!("{}: {e}", path.display());
        let file = draft::open(&path).map_err(at)?;
        flock(&file, FlockOperation::LockExclusive).map_err(|e| at(e.into()))?;
        Ok(Self(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(control_plane: bool) -> Input {
        serde_json::from_value(serde_json::json!({
            "verb": "prepare",
            "cluster": "prod",
            "control_plane": control_plane,
            "control_planes": { "cp1": "10.0.0.1" },
            "assignable": false,
            "api_address": "10.96.0.1",
            "balancer": "127.0.0.1:7445",
        }))
        .unwrap()
    }

    #[test]
    fn a_configuration_says_the_part_and_the_control_planes() {
        let record = Membership::from_configuration(&input(true), "cp1", "10.0.0.1", "CA");
        assert!(record.controls());
        assert_eq!(record.from, Source::Configuration);
        assert_eq!(record.control_planes["cp1"], "10.0.0.1");
        assert!(!Membership::from_configuration(&input(false), "w1", "10.0.0.9", "CA").controls());
    }

    #[test]
    fn a_record_reads_back_as_it_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("membership.json");
        assert_eq!(Membership::read(&path).unwrap(), None);
        let record = Membership {
            by: "alice".into(),
            at: "2026-12-15T09:00:00Z".into(),
            from: Source::Admission,
            ..Membership::from_configuration(&input(false), "w1", "10.0.0.9", "CA")
        };
        record.write(&path).unwrap();
        assert_eq!(Membership::read(&path).unwrap(), Some(record));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"part\": \"worker\"") && text.contains("\"from\": \"admission\""));
    }
}
