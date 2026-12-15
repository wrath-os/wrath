//! Where a node keeps what it's part of, and where its parts read what they start from. Files
//! name each other by these paths as they are on the machine; a [`Layout`] says where they're
//! written, which tests put under a directory of their own.

use std::path::PathBuf;

/// What the node's parts read, made again at every start.
pub const RUN: &str = "/run/kubernetes";
/// Certificates a control plane made for its parts, and their keys.
pub const PKI: &str = "/var/lib/kubernetes/pki";
/// The kubelet's kubeconfig, on a node that was let in.
pub const KUBELET_KUBECONFIG: &str = "/var/lib/kubelet/kubeconfig";

pub struct Layout {
    root: PathBuf,
}

impl Layout {
    /// The machine's own.
    pub fn system() -> Self {
        Self {
            root: PathBuf::from("/"),
        }
    }

    #[cfg(test)]
    pub fn under(root: &std::path::Path) -> Self {
        Self {
            root: root.to_owned(),
        }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    /// Held by every command while it reads or changes the node.
    pub fn lock(&self) -> PathBuf {
        self.at("/run/kubernetes.lock")
    }

    /// What the node keeps across starts.
    pub fn state(&self) -> PathBuf {
        self.at("/var/lib/kubernetes")
    }

    /// What the node is part of.
    pub fn record(&self) -> PathBuf {
        self.state().join("membership.json")
    }

    /// The key a machine that asks to be let in has its certificate for.
    pub fn node_key(&self) -> PathBuf {
        self.state().join("node.key")
    }

    /// What the cluster's keys are encrypted to, for a control plane that asks to be let in.
    pub fn node_age(&self) -> PathBuf {
        self.state().join("node.age")
    }

    /// The machine's host key, which signs what it asks a cluster.
    pub fn host_key(&self) -> PathBuf {
        self.at("/etc/ssh/ssh_host_ed25519_key")
    }

    /// The kubelet's certificates, which it renews.
    pub fn kubelet_pki(&self) -> PathBuf {
        self.at("/var/lib/kubelet/pki")
    }

    /// The cluster's keys, on a control plane that was let in.
    pub fn keys(&self) -> PathBuf {
        self.state().join("keys.json")
    }

    pub fn pki(&self) -> PathBuf {
        self.at(PKI)
    }

    pub fn run(&self) -> PathBuf {
        self.at(RUN)
    }

    /// The configuration's secret `name`, for a node whose configuration names its cluster.
    pub fn secret(&self, name: &str) -> PathBuf {
        self.at("/run/wrath/secrets").join(name)
    }

    /// The balancer's settings the module writes, which a worker adds its control planes to.
    pub fn balancer(&self) -> PathBuf {
        self.at("/etc/kubernetes/haproxy.cfg")
    }

    pub fn kubelet_kubeconfig(&self) -> PathBuf {
        self.at(KUBELET_KUBECONFIG)
    }
}
