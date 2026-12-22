//! Signing a machine in by its identity (decision 0071). A machine signs its starmole node key
//! with its SSH host key, the identity the repository has the public half of, and starmole's auth
//! service asks wrath whether that proves it's the machine it says: `wrath machines sign-in
//! --verify` runs there as the verifier for the kind `wrath`, and `--prove` on the machine as its
//! credential helper. The auth service then certifies the key that connected, with the name and
//! the role's tag the verifier gives, for a day, and the machine's daemon signs in again before
//! that ends.

use std::io::{BufRead, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::release::signature::{self, FileSigner, Key};

/// What a proof's signature is made for, so no other signature passes for one.
pub const NAMESPACE: &str = "wrath-sign-in";

/// How far a proof's time may be from the auth service's clock, either way.
const FRESH: i64 = 5 * 60;

/// The longest line the verifier reads: a proof is a few hundred bytes, and strangers send them.
const LONGEST: u64 = 64 * 1024;

/// How long a certificate from signing in lasts, in seconds; the daemon signs in again before
/// it ends.
pub const LASTS: u64 = 24 * 60 * 60;

/// What a machine says it is, as it's signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// The machine's name, as `machines.toml` gives it.
    pub name: String,
    /// The starmole node id signing in.
    pub node: String,
    /// The starmole network it signs in to, when it knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Seconds since 1970 when it was made.
    pub time: i64,
}

/// A claim and the identity's signature over its exact bytes.
#[derive(Debug, Serialize, Deserialize)]
struct Proof {
    claim: String,
    signature: String,
}

/// What signing in proved, for the auth service to certify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claims {
    pub name: String,
    pub tags: Vec<String>,
    pub ttl: u64,
}

impl Claims {
    /// As a verifier's answer to starmole's auth service.
    pub fn line(&self) -> String {
        serde_json::json!({
            "claims": { "name": self.name, "tags": self.tags, "ttl": self.ttl }
        })
        .to_string()
    }
}

/// A verifier's refusal, as starmole's auth service takes it.
pub fn refusal(why: &str) -> String {
    serde_json::json!({ "refuse": why }).to_string()
}

/// A proof that the machine with the host key in `key`, an OpenSSH private key file's text, is
/// `claim`.
pub fn prove(claim: &Claim, key: &str) -> Result<String, String> {
    let signer = FileSigner::parse(key).map_err(|e| format!("the host key {e}"))?;
    let claim = serde_json::to_string(claim).expect("a claim is JSON");
    let signature = signer.sign_in(NAMESPACE, claim.as_bytes());
    Ok(serde_json::to_string(&Proof { claim, signature }).expect("a proof is JSON"))
}

/// Who is signing in, as starmole's auth service says.
pub struct Signing<'a> {
    /// The node id that connected, which the certificate is for.
    pub peer: &'a str,
    pub network: Option<&'a str>,
    pub now: i64,
}

/// What `proof` proves of the node signing in, checked against the repository at `config`: it's
/// for that node and network, made within minutes, by a machine `machines.toml` lists, and signed
/// by the identity the repository has for it. A revoked identity is one the repository no longer
/// has, as making a new one replaces its public half.
pub fn verify(proof: &str, signing: &Signing, config: &Path) -> Result<Claims, String> {
    let proof: Proof =
        serde_json::from_str(proof.trim()).map_err(|e| format!("that isn't a proof: {e}"))?;
    let claim: Claim =
        serde_json::from_str(&proof.claim).map_err(|e| format!("that isn't a claim: {e}"))?;
    if claim.node != signing.peer {
        return Err(format!(
            "the proof is for the node {}, and {} signs in",
            claim.node, signing.peer
        ));
    }
    if let (Some(claimed), Some(network)) = (&claim.network, signing.network)
        && claimed != network
    {
        return Err(format!("the proof is for the network {claimed}"));
    }
    if (signing.now - claim.time).abs() > FRESH {
        return Err(format!(
            "the proof was made at {}, minutes from this clock; is a clock wrong?",
            crate::switching::utc(claim.time.max(0) as u64)
        ));
    }
    let name = &claim.name;
    let listed = crate::machine::listed(config, name)
        .ok_or_else(|| format!("`machines.toml` lists no machine {name}"))?;
    let file = crate::machine_keys::dir(config, name)
        .join(format!("{}.pub", crate::machine_keys::HOST_KEY));
    let line = std::fs::read_to_string(&file).map_err(|_| {
        format!(
            "the repository has no identity for {name} at {}",
            file.display()
        )
    })?;
    let key = Key::parse(line.trim()).map_err(|e| format!("{}: {e}", file.display()))?;
    signature::signer(&proof.signature, proof.claim.as_bytes(), NAMESPACE, &[key]).map_err(
        |e| match e.as_str() {
            "is by a key not listed" => format!("the proof isn't signed by {name}'s identity"),
            _ => format!("the proof's signature {e}"),
        },
    )?;
    Ok(Claims {
        name: name.clone(),
        tags: vec![listed.role],
        ttl: LASTS,
    })
}

/// Whether `system` signs in by its identity from its first boot: its starmole configuration has
/// a credential helper that the daemon runs by itself, and the auth service to sign in at.
pub fn signs_in(system: &Path) -> bool {
    let Some(config) = std::fs::read_to_string(system.join("etc/starmole/config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
    else {
        return false;
    };
    let Some(credential) = config.get("credential").and_then(toml::Value::as_table) else {
        return false;
    };
    credential.contains_key("helper")
        && credential.contains_key("service")
        && credential.get("renew").and_then(toml::Value::as_bool) == Some(true)
}

/// `wrath machines sign-in --prove`, starmole's credential helper on a machine that signs in: a
/// proof for the node starmole names, by this machine's name and host key.
pub fn prove_here() -> Result<std::process::ExitCode, String> {
    let node = std::env::var("STARMOLE_NODE_ID")
        .map_err(|_| "starmole runs this as its credential helper, with STARMOLE_NODE_ID set")?;
    let given = crate::machine::Given::read(Path::new(crate::machine::MACHINE_FILE))?;
    let name = crate::machine::name(&given).ok_or("this machine has no name to sign in as")?;
    let file = format!("/etc/ssh/{}", crate::machine_keys::HOST_KEY);
    let key = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
    let claim = Claim {
        name,
        node,
        network: std::env::var("STARMOLE_NETWORK").ok(),
        time: crate::release::follow::now(),
    };
    println!("{}", prove(&claim, &key)?);
    Ok(std::process::ExitCode::SUCCESS)
}

/// `wrath machines sign-in --verify`, the verifier starmole's auth service runs for the kind
/// `wrath`: reads `{"proof": "..."}`, and answers with the claims it proves or a refusal.
pub fn verify_here(config: &Path) -> Result<std::process::ExitCode, String> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .take(LONGEST)
        .read_line(&mut line)
        .map_err(|e| format!("reading the proof: {e}"))?;
    let peer = std::env::var("STARMOLE_PEER")
        .map_err(|_| "starmole runs this as its verifier, with STARMOLE_PEER set")?;
    let network = std::env::var("STARMOLE_NETWORK").ok();
    let signing = Signing {
        peer: &peer,
        network: network.as_deref(),
        now: crate::release::follow::now(),
    };
    let answer = serde_json::from_str::<serde_json::Value>(&line)
        .ok()
        .and_then(|hello| hello["proof"].as_str().map(str::to_owned))
        .ok_or_else(|| "starmole gave no proof".to_owned())
        .and_then(|proof| verify(&proof, &signing, config));
    match answer {
        Ok(claims) => {
            eprintln!("{peer} signs in as {}", claims.name);
            println!("{}", claims.line());
        }
        Err(why) => {
            eprintln!("{peer} doesn't sign in: {why}");
            println!("{}", refusal(&why));
        }
    }
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const KEY: &str = include_str!("release/testdata/host_key");
    const PUBLIC: &str = include_str!("release/testdata/host_key.pub");

    /// A repository listing n1 as a worker, with the test host key as its identity.
    fn repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("machines.toml"),
            "n1 = { role = \"worker\" }\n",
        )
        .unwrap();
        let keys = crate::machine_keys::dir(dir.path(), "n1");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::write(keys.join("ssh_host_ed25519_key.pub"), PUBLIC).unwrap();
        dir
    }

    fn claim() -> Claim {
        Claim {
            name: "n1".into(),
            node: "abcd".into(),
            network: Some("net".into()),
            time: NOW,
        }
    }

    fn signing() -> Signing<'static> {
        Signing {
            peer: "abcd",
            network: Some("net"),
            now: NOW,
        }
    }

    fn check(claim: &Claim, signing: &Signing, config: &Path) -> Result<Claims, String> {
        verify(&prove(claim, KEY).unwrap(), signing, config)
    }

    #[test]
    fn a_machine_listed_with_its_identity_gets_its_name_and_role() {
        let repo = repository();
        let claims = check(&claim(), &signing(), repo.path()).unwrap();
        assert_eq!(
            claims,
            Claims {
                name: "n1".into(),
                tags: vec!["worker".into()],
                ttl: LASTS
            }
        );
        assert_eq!(
            claims.line(),
            r#"{"claims":{"name":"n1","tags":["worker"],"ttl":86400}}"#
        );
    }

    #[test]
    fn a_name_machines_toml_doesnt_list_is_refused() {
        let repo = repository();
        let stranger = Claim {
            name: "n2".into(),
            ..claim()
        };
        let error = check(&stranger, &signing(), repo.path()).unwrap_err();
        assert_eq!(error, "`machines.toml` lists no machine n2");
    }

    #[test]
    fn a_machine_without_an_identity_in_the_repository_is_refused() {
        let repo = repository();
        std::fs::remove_dir_all(crate::machine_keys::dir(repo.path(), "n1")).unwrap();
        let error = check(&claim(), &signing(), repo.path()).unwrap_err();
        assert!(
            error.starts_with("the repository has no identity for n1"),
            "{error}"
        );
    }

    #[test]
    fn another_key_or_a_revoked_identity_is_refused() {
        let repo = repository();
        // A new identity made for n1 replaces the one the proof was signed with.
        let other = FileSigner::from_seed([7; 32]).line();
        let keys = crate::machine_keys::dir(repo.path(), "n1");
        std::fs::write(keys.join("ssh_host_ed25519_key.pub"), other).unwrap();
        let error = check(&claim(), &signing(), repo.path()).unwrap_err();
        assert_eq!(error, "the proof isn't signed by n1's identity");
    }

    #[test]
    fn a_proof_for_another_node_or_network_is_refused() {
        let repo = repository();
        let thief = Signing {
            peer: "ef01",
            ..signing()
        };
        let error = check(&claim(), &thief, repo.path()).unwrap_err();
        assert_eq!(error, "the proof is for the node abcd, and ef01 signs in");
        let elsewhere = Signing {
            network: Some("other"),
            ..signing()
        };
        let error = check(&claim(), &elsewhere, repo.path()).unwrap_err();
        assert_eq!(error, "the proof is for the network net");
    }

    #[test]
    fn a_stale_proof_is_refused_and_a_slightly_early_one_taken() {
        let repo = repository();
        let later = Signing {
            now: NOW + FRESH + 1,
            ..signing()
        };
        let error = check(&claim(), &later, repo.path()).unwrap_err();
        assert!(error.starts_with("the proof was made at"), "{error}");
        let early = Signing {
            now: NOW - 60,
            ..signing()
        };
        assert!(check(&claim(), &early, repo.path()).is_ok());
    }

    #[test]
    fn a_system_signs_in_when_its_daemon_runs_the_helper_by_itself() {
        let system = tempfile::tempdir().unwrap();
        assert!(!signs_in(system.path()));
        let config = system.path().join("etc/starmole/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let service = "[credential.service]\nnode = \"n\"\nkinds = [\"wrath\"]\n";
        let by_itself = "[credential]\nhelper = \"h\"\nrenew = true\n";
        std::fs::write(&config, format!("{by_itself}{service}")).unwrap();
        assert!(signs_in(system.path()));
        // One that isn't told the auth service can't find it before it has joined once.
        std::fs::write(&config, by_itself).unwrap();
        assert!(!signs_in(system.path()));
        // A helper only `starmole login` runs leaves the machine waiting for a person.
        std::fs::write(&config, format!("[credential]\nhelper = \"h\"\n{service}")).unwrap();
        assert!(!signs_in(system.path()));
    }

    #[test]
    fn a_changed_claim_or_a_bad_signature_is_refused() {
        let repo = repository();
        let proof = prove(&claim(), KEY).unwrap();
        let changed = proof.replace(r#"\"n1\""#, r#"\"n1\" "#);
        let error = verify(&changed, &signing(), repo.path()).unwrap_err();
        assert_eq!(error, "the proof's signature doesn't match what was signed");
        let garbled: serde_json::Value = serde_json::from_str(&proof).unwrap();
        let garbled = serde_json::json!({ "claim": garbled["claim"], "signature": "nonsense" });
        let error = verify(&garbled.to_string(), &signing(), repo.path()).unwrap_err();
        assert_eq!(error, "the proof's signature isn't an SSH signature");
        let error = verify("hello", &signing(), repo.path()).unwrap_err();
        assert!(error.starts_with("that isn't a proof"), "{error}");
    }
}
