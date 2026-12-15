//! A cluster's keys: its three certificate authorities, for the API, etcd and the API's extensions,
//! the key service accounts' tokens are signed with, the one Secrets are encrypted with in etcd,
//! and the token nodes join with. Control planes get all of it; every node gets the authority's
//! certificate and the token.

use std::io::Read as _;
use std::path::Path;

use base64::Engine as _;
use serde_json::{Value, json};
use time::OffsetDateTime;
use wrath_whole::replace;

use crate::pki::{authority, new_key, public_key};

/// The keys of a new cluster called `cluster`.
pub fn make(cluster: &str) -> Result<Value, String> {
    let now = OffsetDateTime::now_utc();
    let ca = authority(cluster, now)?;
    let etcd = authority(&format!("{cluster} etcd"), now)?;
    let front = authority(&format!("{cluster} front proxy"), now)?;
    let accounts = new_key()?;
    let encryption = base64::engine::general_purpose::STANDARD.encode(random::<32>()?);
    let token: String = random::<32>()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(json!({
        "ca.crt": ca.crt, "ca.key": ca.key,
        "etcd-ca.crt": etcd.crt, "etcd-ca.key": etcd.key,
        "front-proxy-ca.crt": front.crt, "front-proxy-ca.key": front.key,
        "service-accounts.pub": public_key(&accounts)?, "service-accounts.key": accounts,
        "encryption": encryption, "token": token,
    }))
}

/// Writes a new cluster's keys into `dir`, as the configuration's secrets: all of them, for
/// control planes, and what every node has.
pub fn generate(cluster: &str, dir: &Path) -> Result<(), String> {
    let keys = make(cluster)?;
    let node = json!({ "ca.crt": keys["ca.crt"], "token": keys["token"] });
    for (name, value) in [
        ("kubernetes-control-plane", &keys),
        ("kubernetes-node", &node),
    ] {
        let path = dir.join(name);
        let text = serde_json::to_string_pretty(value).expect("JSON values serialize") + "\n";
        replace(&path, text, 0o600).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_node_has_the_authority_and_the_token_and_control_planes_all() {
        let dir = tempfile::tempdir().unwrap();
        generate("prod", dir.path()).unwrap();
        let read = |name: &str| -> Value {
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(name)).unwrap()).unwrap()
        };
        let (keys, node) = (read("kubernetes-control-plane"), read("kubernetes-node"));
        assert_eq!(node["ca.crt"], keys["ca.crt"]);
        assert_eq!(node["token"].as_str().unwrap().len(), 64);
        assert_eq!(node.as_object().unwrap().len(), 2);
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(keys["encryption"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded.len(), 32, "secretbox takes a key of 32 bytes");
        for name in ["ca", "etcd-ca", "front-proxy-ca"] {
            let crt = keys[format!("{name}.crt")].as_str().unwrap();
            assert!(crate::pki::begins(crt).is_ok(), "{name}");
        }
        assert!(
            keys["service-accounts.pub"]
                .as_str()
                .unwrap()
                .contains("PUBLIC KEY")
        );
    }
}
