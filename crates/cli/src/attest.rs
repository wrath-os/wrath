//! Proof by TPM. A machine's endorsement key names its TPM, but anyone can read it and say it's
//! theirs, so `machines` checks with credential activation: the operator's machine encrypts a
//! random secret to the endorsement key, bound to an attestation key the machine's TPM made, and
//! only that TPM can open it. The TPM work is `tpm2` from tpm2-tools: on the operator's machine
//! `makecredential`, which needs no TPM, and on the machine `activatecredential`.

use std::path::Path;
use std::process::Command;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wrath_build::whole;
use wrath_model::Model;

use crate::host::Remote;
use crate::machine::Listed;

/// The attestation key, made the same each time from the endorsement hierarchy's seed, so the
/// key the challenge is bound to in one call is there again in the next with nothing kept.
const AK: &[&str] = &[
    "createprimary",
    "-C",
    "e",
    "-G",
    "rsa2048:rsassa-sha256:null",
    "-g",
    "sha256",
    "-a",
    "fixedtpm|fixedparent|sensitivedataorigin|userwithauth|restricted|sign",
    "-c",
    "ak.ctx",
];

/// How long the challenge's secret is, in bytes.
const SECRET_LEN: usize = 32;

/// The digest `machines.toml` keeps for an endorsement key: `sha256:` and the hex SHA-256 of its
/// public area as the TPM marshals it (a `TPM2B_PUBLIC`, as `tpm2 createek -u` writes it).
pub fn digest(endorsement_key: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(endorsement_key)))
}

/// On the machine: its endorsement key and its attestation key's name, as `attest` with no
/// credential answers, or that it has no TPM.
pub fn keys(tpm2: &Path, device: &Path) -> Result<Value, String> {
    if !device.exists() {
        return Ok(json!({ "tpm": false }));
    }
    let work = work()?;
    let dir = work.path();
    both_keys(tpm2, dir)?;
    tpm(tpm2, dir, &["readpublic", "-c", "ak.ctx", "-n", "ak.name"])?;
    flush(tpm2, dir)?;
    let read = |file: &str| std::fs::read(dir.join(file)).map_err(|e| format!("{file}: {e}"));
    let ak = hex(&read("ak.name")?);
    Ok(json!({ "tpm": true, "ek": BASE64.encode(read("ek.pub")?), "ak": ak }))
}

/// On the machine: the secret in `credential`, which only its TPM can open, as `attest` with a
/// credential answers.
pub fn activate(tpm2: &Path, credential: &[u8]) -> Result<Value, String> {
    let work = work()?;
    let dir = work.path();
    whole::draft::write(dir.join("cred"), credential)
        .map_err(|e| format!("the credential: {e}"))?;
    both_keys(tpm2, dir)?;
    // The endorsement key may only be used with a policy that says the endorsement hierarchy
    // agrees, which a policy session gives.
    tpm(
        tpm2,
        dir,
        &["startauthsession", "--policy-session", "-S", "s.ctx"],
    )?;
    let activated = tpm(tpm2, dir, &["policysecret", "-S", "s.ctx", "-c", "e"]).and_then(|()| {
        tpm(
            tpm2,
            dir,
            &[
                "activatecredential",
                "-c",
                "ak.ctx",
                "-C",
                "ek.ctx",
                "-i",
                "cred",
                "-o",
                "secret",
                "-P",
                "session:s.ctx",
            ],
        )
    });
    let _ = tpm(tpm2, dir, &["flushcontext", "s.ctx"]);
    let _ = flush(tpm2, dir);
    activated?;
    let secret = std::fs::read(dir.join("secret")).map_err(|e| format!("the secret: {e}"))?;
    Ok(json!({ "secret": BASE64.encode(secret) }))
}

/// What a machine says about its TPM: the endorsement key's digest and what a challenge needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub digest: String,
    endorsement_key: Vec<u8>,
    attestation_key: String,
}

impl Claim {
    /// The claim in what `attest` answers with no credential, or none when the machine says it
    /// has no TPM.
    pub fn from_answer(answer: &Value) -> Result<Option<Claim>, String> {
        if answer["tpm"] == json!(false) {
            return Ok(None);
        }
        let endorsement_key = answer["ek"]
            .as_str()
            .and_then(|text| BASE64.decode(text).ok())
            .ok_or("the machine's answer has no endorsement key")?;
        let attestation_key = answer["ak"]
            .as_str()
            .filter(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("the machine's answer has no attestation key's name")?
            .to_owned();
        Ok(Some(Claim {
            digest: digest(&endorsement_key),
            endorsement_key,
            attestation_key,
        }))
    }
}

/// A challenge for `claim`: a random secret, and the credential only the claimed TPM opens, made
/// with `tpm2`, a command to run tpm2-tools' `tpm2` with.
pub fn challenge(claim: &Claim, mut tpm2: Command) -> Result<(Vec<u8>, Vec<u8>), String> {
    let work = work()?;
    let dir = work.path();
    let mut secret = vec![0; SECRET_LEN];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| std::io::Read::read_exact(&mut random, &mut secret))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    let ek = dir.join("ek.pub");
    let secret_file = dir.join("secret");
    let credential = dir.join("cred");
    whole::draft::write(&ek, &claim.endorsement_key).map_err(|e| e.to_string())?;
    whole::draft::write(&secret_file, &secret).map_err(|e| e.to_string())?;
    tpm2.args(["makecredential", "-T", "none", "-u"])
        .arg(&ek)
        .arg("-s")
        .arg(&secret_file)
        .args(["-n", &claim.attestation_key, "-o"])
        .arg(&credential);
    wrath_build::process::output(&mut tpm2, "`tpm2 makecredential` failed")?;
    let credential = std::fs::read(&credential).map_err(|e| format!("the credential: {e}"))?;
    Ok((secret, credential))
}

/// Whether the machine's answer to a challenge is `secret`, compared in constant time.
pub fn answered(secret: &[u8], answer: &Value) -> bool {
    let Some(given) = answer["secret"]
        .as_str()
        .and_then(|text| BASE64.decode(text).ok())
    else {
        return false;
    };
    given.len() == secret.len() && given.iter().zip(secret).fold(0, |d, (a, b)| d | (a ^ b)) == 0
}

/// Which entry of `machines.toml` a machine is, from what it claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen<'a> {
    /// It has the TPM `machines.toml` gives this machine, and proved it.
    Is(&'a str),
    /// It has this machine's firmware UUID, which proves nothing, and nothing says otherwise.
    LooksLike(&'a str),
    /// It says it has this machine's TPM, and couldn't prove it.
    FailedAs(&'a str),
    /// It has this machine's UUID, and a TPM other than the one it was accepted with.
    OtherTpm(&'a str),
    /// No entry.
    Unknown,
}

impl std::fmt::Display for Seen<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Seen::Is(name) => write!(f, "is {name}"),
            Seen::LooksLike(name) => write!(f, "looks like {name}"),
            Seen::FailedAs(name) => write!(f, "claims {name}'s TPM but failed the challenge"),
            Seen::OtherTpm(name) => write!(f, "has {name}'s UUID but another TPM"),
            Seen::Unknown => Ok(()),
        }
    }
}

/// Which of `listed` a machine with TPM digest `digest` and firmware UUID `uuid` is. `proves`
/// runs the challenge, and only when an entry has that digest.
pub fn seen<'a>(
    listed: &'a [Listed],
    digest: Option<&str>,
    uuid: Option<&str>,
    proves: impl FnOnce() -> Result<bool, String>,
) -> Result<Seen<'a>, String> {
    if let Some(digest) = digest
        && let Some(entry) = listed.iter().find(|l| l.tpm.as_deref() == Some(digest))
    {
        return Ok(if proves()? {
            Seen::Is(&entry.name)
        } else {
            Seen::FailedAs(&entry.name)
        });
    }
    Ok(
        match uuid.and_then(|uuid| crate::machines::listed_as(listed, uuid)) {
            Some(entry) if entry.tpm.is_some() => Seen::OtherTpm(&entry.name),
            Some(entry) => Seen::LooksLike(&entry.name),
            None => Seen::Unknown,
        },
    )
}

/// A command that runs tpm2-tools' `tpm2` here, which the operator's side of a challenge needs.
pub type Tpm2<'a> = &'a dyn Fn() -> Result<Command, String>;

/// `tpm2` as it's installed here, or else built from the recipes `model` has.
pub fn tpm2(model: impl FnOnce() -> Result<Model, String>) -> Result<Command, String> {
    match crate::run::installed("tpm2") {
        Some(program) => Ok(Command::new(program)),
        None => crate::run::program_of(&model()?, "tpm2-tools", "tpm2"),
    }
}

/// What `remote` claims of its TPM: none when it has none, or its agent is too old to say.
pub fn claim(remote: &Remote) -> Option<Claim> {
    let answer = remote.attest(None).ok()?;
    Claim::from_answer(&answer).ok().flatten()
}

/// Whether `remote` opens a challenge for `claim`, which only the TPM it claims can.
pub fn proves(remote: &Remote, claim: &Claim, tpm2: Tpm2) -> Result<bool, String> {
    let (secret, credential) = challenge(claim, tpm2()?)?;
    Ok(remote
        .attest(Some(&credential))
        .is_ok_and(|answer| answered(&secret, &answer)))
}

/// Which of `listed` `remote` is, with the hardware it reports.
pub fn which<'a>(
    listed: &'a [Listed],
    remote: &Remote,
    hardware: &Value,
    tpm2: Tpm2,
) -> Result<Seen<'a>, String> {
    let claim = claim(remote);
    let digest = claim.as_ref().map(|claim| claim.digest.as_str());
    seen(listed, digest, crate::machines::uuid(hardware), || {
        proves(remote, claim.as_ref().expect("a digest is claimed"), tpm2)
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn work() -> Result<tempfile::TempDir, String> {
    tempfile::tempdir().map_err(|e| format!("a directory to work in: {e}"))
}

fn tpm(tpm2: &Path, dir: &Path, args: &[&str]) -> Result<(), String> {
    let mut command = Command::new(tpm2);
    command.args(args).current_dir(dir);
    wrath_build::process::output(&mut command, &format!("`tpm2 {}` failed", args[0])).map(|_| ())
}

/// Makes the endorsement key, its public part in `ek.pub`, and the attestation key in `dir`, as
/// contexts the commands after load again.
fn both_keys(tpm2: &Path, dir: &Path) -> Result<(), String> {
    tpm(
        tpm2,
        dir,
        &["createek", "-G", "rsa", "-u", "ek.pub", "-c", "ek.ctx"],
    )?;
    flush(tpm2, dir)?;
    tpm(tpm2, dir, AK)?;
    flush(tpm2, dir)
}

/// Takes what the last command left loaded out of the TPM, which has room for few.
fn flush(tpm2: &Path, dir: &Path) -> Result<(), String> {
    tpm(tpm2, dir, &["flushcontext", "-t"])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(name: &str, uuid: Option<&str>, tpm: Option<&str>) -> Listed {
        Listed {
            name: name.into(),
            role: "worker".into(),
            hardware: None,
            uuid: uuid.map(str::to_owned),
            tpm: tpm.map(str::to_owned),
            values: Default::default(),
        }
    }

    #[test]
    fn a_machine_is_its_entry_only_when_it_proves_the_tpm() {
        let listed = [
            listed("n1", Some("u1"), Some("sha256:aa")),
            listed("n2", Some("u2"), None),
        ];
        assert_eq!(
            seen(&listed, Some("sha256:aa"), None, || Ok(true)).unwrap(),
            Seen::Is("n1")
        );
        assert_eq!(
            seen(&listed, Some("sha256:aa"), Some("u1"), || Ok(false)).unwrap(),
            Seen::FailedAs("n1")
        );
        // A UUID proves nothing, but says what it looks like when no TPM says otherwise.
        assert_eq!(
            seen(&listed, None, Some("U2"), || unreachable!()).unwrap(),
            Seen::LooksLike("n2")
        );
        assert_eq!(
            seen(&listed, Some("sha256:bb"), Some("u2"), || unreachable!()).unwrap(),
            Seen::LooksLike("n2")
        );
        assert_eq!(
            seen(&listed, Some("sha256:bb"), Some("u1"), || unreachable!()).unwrap(),
            Seen::OtherTpm("n1")
        );
        assert_eq!(
            seen(&listed, None, Some("u1"), || unreachable!()).unwrap(),
            Seen::OtherTpm("n1")
        );
        assert_eq!(
            seen(&listed, Some("sha256:bb"), None, || unreachable!()).unwrap(),
            Seen::Unknown
        );
        assert_eq!(
            seen(&listed, None, None, || unreachable!()).unwrap(),
            Seen::Unknown
        );
    }

    #[test]
    fn what_a_machine_is_reads_as_a_person_says_it() {
        assert_eq!(Seen::Is("n1").to_string(), "is n1");
        assert_eq!(Seen::LooksLike("n1").to_string(), "looks like n1");
        assert_eq!(
            Seen::FailedAs("n1").to_string(),
            "claims n1's TPM but failed the challenge"
        );
        assert_eq!(
            Seen::OtherTpm("n1").to_string(),
            "has n1's UUID but another TPM"
        );
    }

    #[test]
    fn a_claim_is_the_digest_of_the_endorsement_key_and_the_attestation_keys_name() {
        let answer = json!({ "tpm": true, "ek": BASE64.encode(b"ek"), "ak": "000b12ab" });
        let claim = Claim::from_answer(&answer).unwrap().unwrap();
        assert_eq!(claim.digest, digest(b"ek"));
        assert!(wrath_eval::is_digest(&claim.digest), "{}", claim.digest);
        assert_eq!(Claim::from_answer(&json!({ "tpm": false })).unwrap(), None);
        // The name goes on a command line, so it's hex and nothing else.
        let bad = json!({ "tpm": true, "ek": BASE64.encode(b"ek"), "ak": "-o /etc/x" });
        assert!(Claim::from_answer(&bad).is_err());
        assert!(Claim::from_answer(&json!({ "tpm": true, "ak": "00" })).is_err());
    }

    #[test]
    fn only_the_secret_itself_answers_a_challenge() {
        let secret = [7u8; SECRET_LEN];
        assert!(answered(
            &secret,
            &json!({ "secret": BASE64.encode(secret) })
        ));
        assert!(!answered(
            &secret,
            &json!({ "secret": BASE64.encode([8u8; SECRET_LEN]) })
        ));
        assert!(!answered(
            &secret,
            &json!({ "secret": BASE64.encode([7u8; 31]) })
        ));
        assert!(!answered(&secret, &json!({ "secret": "not base64!" })));
        assert!(!answered(&secret, &json!({})));
    }
}
