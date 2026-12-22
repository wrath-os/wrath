//! Requests to reset or wipe a machine (decision 0071): a person signs one naming exactly one
//! machine, for minutes, with a key `agent.reset_signed_by` lists. The machine's agent checks it
//! and hands over to base, which checks it again before it erases anything.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use wrath_model::Model;

use crate::release::signature::{self, Key};

/// What a reset request's signature is made for, so no other signature passes for one.
pub const NAMESPACE: &str = "wrath-reset";

/// How long a request lasts, from when it's made.
pub const LASTS: i64 = 10 * 60;

/// The longest a request may last, so one can't be made to stay valid for good.
const LONGEST: i64 = 60 * 60;

/// What a request asks of a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Erase the data disks and install again, keeping the identity and the name.
    Reset,
    /// Erase the data disks and the sealed identity, and power off.
    Wipe,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Reset => "reset",
            Kind::Wipe => "wipe",
        }
    }
}

/// A request as it's signed, field for field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub kind: String,
    /// The machine's name, as `machines.toml` and the machine itself say it.
    pub name: String,
    /// Its starmole node id, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Its firmware's UUID, when it reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// The system base installs, by its name in the store, when the request names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Discard every block of the data disks, not only their keys.
    #[serde(default)]
    pub clean: bool,
    /// Seconds since 1970 after which nothing takes it.
    pub expires: i64,
    /// Makes each request its own, so two made in the same second differ.
    pub nonce: String,
}

impl Request {
    /// The request's bytes, as they're signed and sent.
    pub fn text(&self) -> String {
        serde_json::to_string_pretty(self).expect("a request is JSON") + "\n"
    }
}

/// What a machine says identifies it, as far as it has each.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub name: Option<String>,
    pub node: Option<String>,
    pub uuid: Option<String>,
    /// The system it runs, by its name in the store.
    pub running: Option<String>,
}

/// The machine a request has to name.
pub struct Me<'a> {
    pub name: &'a str,
    pub node: Option<&'a str>,
    pub uuid: Option<&'a str>,
}

/// The request in `text`, checked: signed by one of `keys` as a reset request, for `me`, of a
/// kind wrath knows, and, with `now`, not ended and not lasting longer than an hour. Base checks
/// it without the clock, since it was checked when the agent took it and booting takes a while.
pub fn verify(
    text: &[u8],
    signature: &str,
    keys: &[Key],
    me: &Me,
    now: Option<i64>,
) -> Result<(Request, Kind), String> {
    if keys.is_empty() {
        return Err(
            "this machine takes no reset requests: its configuration lists no keys in \
             `agent.reset_signed_by`"
                .into(),
        );
    }
    signature::signer(signature.trim(), text, NAMESPACE, keys)
        .map_err(|e| format!("the request's signature {e}"))?;
    let request: Request =
        serde_json::from_slice(text).map_err(|e| format!("that isn't a reset request: {e}"))?;
    let kind = match request.kind.as_str() {
        "reset" => Kind::Reset,
        "wipe" => Kind::Wipe,
        other => {
            return Err(format!(
                "the request asks to `{other}`, which isn't reset or wipe"
            ));
        }
    };
    if request.name != me.name {
        return Err(format!(
            "the request is for {}, and this is {}",
            request.name, me.name
        ));
    }
    if request.node.as_deref() != me.node {
        return Err(format!(
            "the request is for the node {}, and this is {}",
            request.node.as_deref().unwrap_or("none"),
            me.node.unwrap_or("none")
        ));
    }
    if request.uuid.as_deref() != me.uuid {
        return Err(format!(
            "the request is for the firmware UUID {}, and this machine's is {}",
            request.uuid.as_deref().unwrap_or("none"),
            me.uuid.unwrap_or("none")
        ));
    }
    if let Some(now) = now {
        if request.expires <= now {
            return Err(format!(
                "the request ended at {}; make another",
                crate::switching::utc(request.expires.max(0) as u64)
            ));
        }
        if request.expires > now + LONGEST {
            return Err("the request lasts longer than an hour, which none may".into());
        }
    }
    Ok((request, kind))
}

/// The keys `model` lists for reset requests, as written.
pub fn signers(model: &Model) -> Vec<String> {
    crate::release::follow::listed(model, "agent.reset_signed_by")
}

/// The keys `lines` lists, as `agent.reset_signed_by` gives them.
pub fn keys(lines: &[String]) -> Result<Vec<Key>, String> {
    lines
        .iter()
        .map(|line| Key::parse(line).map_err(|e| format!("agent.reset_signed_by: {e}")))
        .collect()
}

/// `text` signed as a reset request with the SSH key at `key`, by `ssh-keygen`, which asks for
/// its passphrase or a touch of a hardware key itself.
pub fn sign(text: &str, key: &Path) -> Result<String, String> {
    let mut child = Command::new("ssh-keygen")
        .args(["-q", "-Y", "sign", "-n", NAMESPACE, "-f"])
        .arg(key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run ssh-keygen: {e}"))?;
    child
        .stdin
        .take()
        .expect("piped")
        .write_all(text.as_bytes())
        .map_err(|e| format!("ssh-keygen: {e}"))?;
    let out = child
        .wait_with_output()
        .map_err(|e| format!("ssh-keygen: {e}"))?;
    if !out.status.success() {
        return Err(format!("ssh-keygen didn't sign with {}", key.display()));
    }
    String::from_utf8(out.stdout).map_err(|_| "ssh-keygen signed with something not text".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::signature::tests::FileKey;

    const NOW: i64 = 1_800_000_000;

    fn request() -> Request {
        Request {
            kind: "reset".into(),
            name: "n1".into(),
            node: Some("abc".into()),
            uuid: Some("4c4c".into()),
            system: None,
            clean: false,
            expires: NOW + LASTS,
            nonce: "x".into(),
        }
    }

    fn me() -> Me<'static> {
        Me {
            name: "n1",
            node: Some("abc"),
            uuid: Some("4c4c"),
        }
    }

    fn check(
        request: &Request,
        signer: &FileKey,
        me: &Me,
        now: Option<i64>,
    ) -> Result<Kind, String> {
        let text = request.text();
        let signature = signer.sign_in(NAMESPACE, text.as_bytes());
        let keys = keys(&[FileKey::new(1).line()]).unwrap();
        verify(text.as_bytes(), &signature, &keys, me, now).map(|(_, kind)| kind)
    }

    #[test]
    fn a_request_signed_for_this_machine_is_taken() {
        assert_eq!(
            check(&request(), &FileKey::new(1), &me(), Some(NOW)),
            Ok(Kind::Reset)
        );
        let wipe = Request {
            kind: "wipe".into(),
            ..request()
        };
        assert_eq!(
            check(&wipe, &FileKey::new(1), &me(), Some(NOW)),
            Ok(Kind::Wipe)
        );
    }

    #[test]
    fn a_request_by_a_key_not_listed_is_refused() {
        let error = check(&request(), &FileKey::new(2), &me(), Some(NOW)).unwrap_err();
        assert!(error.contains("not listed"), "{error}");
    }

    #[test]
    fn a_signature_over_other_bytes_or_for_releases_is_refused() {
        let text = request().text();
        let keys = keys(&[FileKey::new(1).line()]).unwrap();
        let other = Request {
            name: "n2".into(),
            ..request()
        }
        .text();
        let signature = FileKey::new(1).sign_in(NAMESPACE, other.as_bytes());
        assert!(verify(text.as_bytes(), &signature, &keys, &me(), Some(NOW)).is_err());
        let release = FileKey::new(1).sign(text.as_bytes());
        let error = verify(text.as_bytes(), &release, &keys, &me(), Some(NOW)).unwrap_err();
        assert!(error.contains("wrath-release"), "{error}");
    }

    #[test]
    fn a_request_for_another_machine_is_refused() {
        let key = FileKey::new(1);
        let other = Me { name: "n2", ..me() };
        assert!(
            check(&request(), &key, &other, Some(NOW))
                .unwrap_err()
                .contains("this is n2")
        );
        let other = Me {
            node: Some("def"),
            ..me()
        };
        assert!(
            check(&request(), &key, &other, Some(NOW))
                .unwrap_err()
                .contains("node")
        );
        let other = Me { node: None, ..me() };
        assert!(
            check(&request(), &key, &other, Some(NOW))
                .unwrap_err()
                .contains("node")
        );
        let other = Me {
            uuid: Some("ffff"),
            ..me()
        };
        assert!(
            check(&request(), &key, &other, Some(NOW))
                .unwrap_err()
                .contains("UUID")
        );
        let other = Me { uuid: None, ..me() };
        assert!(
            check(&request(), &key, &other, Some(NOW))
                .unwrap_err()
                .contains("UUID")
        );
    }

    #[test]
    fn a_request_that_ended_or_lasts_too_long_is_refused_until_base_checks_it() {
        let key = FileKey::new(1);
        let ended = check(&request(), &key, &me(), Some(NOW + LASTS)).unwrap_err();
        assert!(ended.contains("ended"), "{ended}");
        let long = Request {
            expires: NOW + LONGEST + 1,
            ..request()
        };
        assert!(
            check(&long, &key, &me(), Some(NOW))
                .unwrap_err()
                .contains("longer")
        );
        assert_eq!(check(&request(), &key, &me(), None), Ok(Kind::Reset));
    }

    #[test]
    fn a_kind_wrath_doesnt_know_is_refused() {
        let other = Request {
            kind: "reformat".into(),
            ..request()
        };
        let error = check(&other, &FileKey::new(1), &me(), Some(NOW)).unwrap_err();
        assert!(error.contains("`reformat`"), "{error}");
    }

    #[test]
    fn a_machine_listing_no_keys_takes_no_requests() {
        let text = request().text();
        let signature = FileKey::new(1).sign_in(NAMESPACE, text.as_bytes());
        let error = verify(text.as_bytes(), &signature, &[], &me(), Some(NOW)).unwrap_err();
        assert!(error.contains("agent.reset_signed_by"), "{error}");
    }

    #[test]
    fn something_else_signed_is_no_request() {
        let text = b"not json";
        let signature = FileKey::new(1).sign_in(NAMESPACE, text);
        let keys = keys(&[FileKey::new(1).line()]).unwrap();
        let error = verify(text, &signature, &keys, &me(), Some(NOW)).unwrap_err();
        assert!(error.contains("isn't a reset request"), "{error}");
    }
}
