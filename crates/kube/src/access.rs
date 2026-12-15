//! Who may do what in the cluster: the access a control plane applies when its API starts, and
//! the renewals of nodes' certificates it approves.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use serde_json::Value;
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::prelude::FromDer as _;

use crate::admission::ETCD_JOINED;
use crate::cluster::{Api, Entry, MACHINES};
use crate::paths::Layout;
use crate::record::{Membership, Source};
use crate::system::read_text;

/// What the module says nodes and admins may do.
const ACCESS: &str = "/etc/kubernetes/access.json";
/// The ConfigMap that says whose turn it is to upgrade.
const UPGRADE: &str = "wrath-upgrade";

/// Applies who may do what in the cluster, which nodes need before they can join, and marks this
/// machine as a control plane once it has.
pub fn access(layout: &Layout) -> Result<(), String> {
    let record = Membership::read(&layout.record())?.ok_or("this machine is in no cluster")?;
    let api = Api::admin();
    let args = [
        "apply",
        "--server-side",
        "--force-conflicts",
        "--field-manager=wrath",
    ];
    api.kubectl(&[&args[..], &["-f", ACCESS]].concat())?;
    // Roles a line of `services.kubernetes.access` gave go when the line does.
    let applied: Value = serde_json::from_str(&read_text(Path::new(ACCESS))?)
        .map_err(|e| format!("{ACCESS}: {e}"))?;
    let kept: Vec<&str> = names(&applied).collect();
    let bindings = api.json(&["get", "clusterrolebinding", "-l", "wrath.build/access"])?;
    for old in names(&bindings).filter(|name| !kept.contains(name)) {
        api.kubectl(&["delete", "clusterrolebinding", old])?;
    }
    for map in [UPGRADE, MACHINES] {
        if api
            .kubectl(&["-n", "kube-system", "get", "configmap", map])
            .is_err()
        {
            api.kubectl(&["-n", "kube-system", "create", "configmap", map])?;
        }
    }
    // The one that made the cluster wasn't let in by another.
    if record.from == Source::Admission {
        let mut machines = api.machines()?;
        if machines.entry(&record.name).is_none() {
            let entry = Entry {
                part: Some(record.part),
                address: record.address.clone(),
                host: record.host.clone(),
                by: record.by.clone(),
                at: record.at.clone(),
            };
            machines.admit(&record.name, &entry);
            api.replace(machines.value())?;
        }
    }
    while api.kubectl(&["get", "node", &record.name]).is_err() {
        std::thread::sleep(Duration::from_secs(2));
    }
    let role = "node-role.kubernetes.io/control-plane=";
    api.kubectl(&["label", "--overwrite", "node", &record.name, role])
        .map(drop)
}

fn names(list: &Value) -> impl Iterator<Item = &str> {
    let items = list["items"].as_array().into_iter().flatten();
    items.filter_map(|item| item["metadata"]["name"].as_str())
}

/// Approves nodes' requests to renew their own certificates, each for its own name only. Not those
/// of a machine that was taken out, which Kubernetes would do: it can't revoke a certificate, and
/// this way one ends within 30 days.
pub fn approve(layout: &Layout) -> Result<(), String> {
    if Membership::read(&layout.record())?.is_none() {
        return Err("this machine is in no cluster".into());
    }
    if !Path::new(ETCD_JOINED).exists() {
        return Ok(());
    }
    let api = Api::admin();
    let asked = api.json(&["get", "certificatesigningrequests"])?;
    let asked: Vec<(&str, &str, &str)> = asked["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|csr| {
            csr["status"]["conditions"]
                .as_array()
                .is_none_or(Vec::is_empty)
        })
        .filter_map(|csr| {
            let spec = &csr["spec"];
            let node = spec["username"].as_str()?.strip_prefix("system:node:")?;
            let groups = spec["groups"].as_array()?;
            (spec["signerName"] == "kubernetes.io/kube-apiserver-client-kubelet"
                && groups.iter().any(|group| group == "system:nodes"))
            .then_some((
                csr["metadata"]["name"].as_str()?,
                node,
                spec["request"].as_str()?,
            ))
        })
        .collect();
    if asked.is_empty() {
        return Ok(());
    }
    let machines = api.machines()?;
    let gone = machines.gone();
    for (id, node, request) in asked {
        if let Err(subject) = own(request, node) {
            eprintln!("{node} asks for a certificate that isn't its own: {subject}");
            continue;
        }
        let verdict = if gone.contains(&node) {
            "deny"
        } else {
            "approve"
        };
        print!("{}", api.kubectl(&["certificate", verdict, id])?);
    }
    Ok(())
}

/// Whether the certificate `request`, as Kubernetes keeps it, is signed by its key and names the
/// node `node` and nothing else. Its subject, when it doesn't.
fn own(request: &str, node: &str) -> Result<(), String> {
    let bad = || "not a certificate request".to_owned();
    let pem = base64::engine::general_purpose::STANDARD
        .decode(request)
        .map_err(|_| bad())?;
    let (_, pem) = x509_parser::pem::parse_x509_pem(&pem).map_err(|_| bad())?;
    let (_, csr) = X509CertificationRequest::from_der(&pem.contents).map_err(|_| bad())?;
    csr.verify_signature()
        .map_err(|_| "a signature that isn't its key's".to_owned())?;
    let subject = &csr.certification_request_info.subject;
    let mut parts: Vec<(String, String)> = subject
        .iter_attributes()
        .map(|attribute| {
            let kind = match attribute.attr_type().to_id_string().as_str() {
                "2.5.4.3" => "CN".to_owned(),
                "2.5.4.10" => "O".to_owned(),
                other => other.to_owned(),
            };
            (kind, attribute.as_str().unwrap_or_default().to_owned())
        })
        .collect();
    parts.sort();
    let wanted = [
        ("CN".to_owned(), format!("system:node:{node}")),
        ("O".into(), "system:nodes".into()),
    ];
    if parts == wanted {
        Ok(())
    } else {
        Err(subject.to_string())
    }
}

#[cfg(test)]
mod tests {
    use rcgen::{CertificateParams, DnType, KeyPair};

    use super::*;

    fn request(subject: &[(DnType, &str)]) -> String {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        for (kind, value) in subject {
            params.distinguished_name.push(kind.clone(), *value);
        }
        let pem = params.serialize_request(&key).unwrap().pem().unwrap();
        base64::engine::general_purpose::STANDARD.encode(pem)
    }

    #[test]
    fn a_node_renews_only_its_own_certificate() {
        let mine = [
            (DnType::OrganizationName, "system:nodes"),
            (DnType::CommonName, "system:node:w1"),
        ];
        assert_eq!(own(&request(&mine), "w1"), Ok(()));
        assert!(own(&request(&mine), "w2").is_err());
        let more = [
            (DnType::OrganizationName, "system:nodes"),
            (DnType::CommonName, "system:node:w1"),
            (DnType::OrganizationalUnitName, "extra"),
        ];
        assert!(own(&request(&more), "w1").is_err());
        let masters = [
            (DnType::OrganizationName, "system:masters"),
            (DnType::CommonName, "system:node:w1"),
        ];
        assert!(own(&request(&masters), "w1").is_err());
        assert!(own("not base64!", "w1").is_err());
    }
}
