//! Which release a machine takes (decision 0066): a function of the releases found, what the
//! machine accepted before, the keys its running configuration lists, and the clock.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::record::Release;
use super::signature::{self, Key};

/// How far ahead of the clock a release may be issued and still count as issued.
pub(crate) const SLACK: i64 = 5 * 60;

/// What a machine has accepted, kept outside generations so a rollback can't undo it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Accepted {
    pub serial: u64,
    pub issued: i64,
    /// The hash of the record's bytes, so another record under the same serial shows.
    pub hash: String,
    /// Signer keys a release took away, which this machine never trusts again.
    #[serde(default)]
    pub retired: Vec<String>,
}

/// What the running configuration says about following releases.
pub(crate) struct Rules<'a> {
    /// The machine's name, as releases name it.
    pub name: &'a str,
    /// The repository the machine follows, without a `//dir`.
    pub repository: &'a str,
    /// `updates.signed_by`, as written.
    pub signed_by: &'a [String],
    /// `updates.signatures`.
    pub signatures: usize,
}

/// A release as found where releases are kept.
pub(crate) struct Found {
    /// The serial its file is named with.
    pub serial: u64,
    pub record: Vec<u8>,
    /// Its `.sig` file, empty when there is none.
    pub signatures: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    /// Apply this one: newer than what runs and passing every rule.
    Take { release: Release, hash: String },
    /// Nothing newer passes, and nothing waits.
    Nothing,
    /// Nothing to take yet, for this reason.
    Wait(String),
    /// Nothing can be taken until someone sees to it, for this reason.
    Held(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    pub choice: Choice,
    /// Newer releases passed over, newest first, each with why.
    pub refused: Vec<(u64, String)>,
}

/// The hash a record is accepted by.
pub(crate) fn hash(record: &[u8]) -> String {
    let digest = Sha256::digest(record);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256-{hex}")
}

/// The newest release in `found` this machine takes, going from the newest down to what it
/// accepted before.
pub(crate) fn choose(
    found: &[Found],
    accepted: Option<&Accepted>,
    rules: &Rules,
    now: i64,
) -> Result<Decision, String> {
    let keys = trusted(rules, accepted)?;
    if keys.len() < rules.signatures {
        let held = format!(
            "the configuration that runs needs {} signatures, but only {} of the keys it lists \
             are still trusted here, since a release retired the others; `wrath apply` takes \
             the release this machine took last",
            rules.signatures,
            keys.len()
        );
        return Ok(Decision {
            choice: Choice::Held(held),
            refused: Vec::new(),
        });
    }
    if let Some(accepted) = accepted
        && now + SLACK < accepted.issued
    {
        let wait = format!(
            "the clock is earlier than release {} was issued, so it's wrong: waiting for the \
             time to be set",
            accepted.serial
        );
        return Ok(Decision {
            choice: Choice::Wait(wait),
            refused: Vec::new(),
        });
    }
    let mut newest_first: Vec<&Found> = found.iter().collect();
    newest_first.sort_by_key(|found| std::cmp::Reverse(found.serial));
    let mut refused = Vec::new();
    let mut waiting = None;
    for found in newest_first {
        let hash = hash(&found.record);
        if let Some(accepted) = accepted {
            if found.serial < accepted.serial {
                break;
            }
            if found.serial == accepted.serial {
                // Only a record enough trusted keys signed is evidence; anything else is noise
                // whoever keeps releases could add.
                let signed = signature::signers(&found.signatures, &found.record, &keys).len();
                if hash != accepted.hash && signed >= rules.signatures {
                    let why = "isn't the record this machine took under the same serial: someone \
                               signed two releases as one";
                    refused.push((found.serial, why.to_owned()));
                }
                break;
            }
        }
        match check(found, &keys, rules, now) {
            Ok(release) => {
                let choice = Choice::Take { release, hash };
                return Ok(Decision { choice, refused });
            }
            Err(Check::Wait(why)) => {
                waiting.get_or_insert((found.serial, why));
            }
            Err(Check::Refuse(why)) => refused.push((found.serial, why)),
        }
    }
    let choice = match waiting {
        Some((serial, why)) => Choice::Wait(format!("release {serial} {why}")),
        None => Choice::Nothing,
    };
    Ok(Decision { choice, refused })
}

enum Check {
    Wait(String),
    Refuse(String),
}

/// The keys in `signed_by`, less those a release retired on this machine.
fn trusted(rules: &Rules, accepted: Option<&Accepted>) -> Result<Vec<Key>, String> {
    let retired: Vec<Key> = accepted
        .map(|accepted| &accepted.retired[..])
        .unwrap_or_default()
        .iter()
        .filter_map(|line| Key::parse(line).ok())
        .collect();
    let mut keys = Vec::new();
    for line in rules.signed_by {
        let key = Key::parse(line).map_err(|e| format!("updates.signed_by: {e}"))?;
        if !retired.contains(&key) {
            keys.push(key);
        }
    }
    Ok(keys)
}

fn check(found: &Found, keys: &[Key], rules: &Rules, now: i64) -> Result<Release, Check> {
    let text =
        std::str::from_utf8(&found.record).map_err(|_| Check::Refuse("isn't text".into()))?;
    let release = Release::parse(text).map_err(Check::Refuse)?;
    if release.serial != found.serial {
        let why = format!("says it's release {}", release.serial);
        return Err(Check::Refuse(why));
    }
    if release.repository != rules.repository {
        let why = format!(
            "is a release of `{}`, not `{}`",
            release.repository, rules.repository
        );
        return Err(Check::Refuse(why));
    }
    let signers = signature::signers(&found.signatures, &found.record, keys);
    if signers.len() < rules.signatures {
        let why = format!(
            "is signed by {} of the {} keys this machine needs",
            signers.len(),
            rules.signatures
        );
        return Err(Check::Refuse(why));
    }
    if release.issued > now + SLACK {
        return Err(Check::Wait(
            "is issued later than the clock says it is now".into(),
        ));
    }
    if !release.systems.contains_key(rules.name) {
        let why = format!("pins no system for `{}`", rules.name);
        return Err(Check::Refuse(why));
    }
    Ok(release)
}

#[cfg(test)]
mod tests {
    use super::super::record::tests::text;
    use super::super::signature::tests::FileKey;
    use super::*;

    const NOW: i64 = 1_797_415_200; // 2026-12-16T10:00:00Z

    /// Release `serial`, issued at `issued`, signed by `signers`.
    fn found(serial: u64, issued: &str, signers: &[&FileKey]) -> Found {
        let record = text(serial, issued).into_bytes();
        let signatures = signers.iter().map(|s| s.sign(&record)).collect();
        Found {
            serial,
            record,
            signatures,
        }
    }

    fn decide(
        found: &[Found],
        accepted: Option<&Accepted>,
        signed_by: &[String],
        signatures: usize,
    ) -> Decision {
        let rules = Rules {
            name: "cp1",
            repository: "github:acme/fleet",
            signed_by,
            signatures,
        };
        choose(found, accepted, &rules, NOW).unwrap()
    }

    fn taken(decision: &Decision) -> u64 {
        match &decision.choice {
            Choice::Take { release, .. } => release.serial,
            other => panic!("took nothing: {other:?}"),
        }
    }

    const EARLIER: &str = "2026-12-15T10:00:00Z";

    #[test]
    fn takes_the_newest_signed_release() {
        let ci = FileKey::new(1);
        let found = [found(1, EARLIER, &[&ci]), found(2, EARLIER, &[&ci])];
        let decision = decide(&found, None, &[ci.line()], 1);
        assert_eq!(taken(&decision), 2);
        assert!(decision.refused.is_empty());
    }

    #[test]
    fn staging_skips_what_a_person_never_signed() {
        let (ci, alice) = (FileKey::new(1), FileKey::new(2));
        let found = [
            found(1, EARLIER, &[&ci, &alice]),
            found(2, EARLIER, &[&ci, &alice]),
            found(3, EARLIER, &[&ci]),
        ];
        let test = decide(&found, None, &[ci.line()], 1);
        assert_eq!(taken(&test), 3);
        let prod = decide(&found, None, &[ci.line(), alice.line()], 2);
        assert_eq!(taken(&prod), 2);
        assert_eq!(
            prod.refused,
            [(
                3,
                "is signed by 1 of the 2 keys this machine needs".to_owned()
            )]
        );
    }

    #[test]
    fn one_key_signing_twice_counts_once() {
        let (ci, alice) = (FileKey::new(1), FileKey::new(2));
        let found = [found(1, EARLIER, &[&ci, &ci])];
        let decision = decide(&found, None, &[ci.line(), alice.line()], 2);
        assert_eq!(decision.choice, Choice::Nothing);
    }

    #[test]
    fn refuses_a_forgery() {
        let (ci, mallory) = (FileKey::new(1), FileKey::new(9));
        let mut forged = found(2, EARLIER, &[&ci]);
        forged.record = text(2, EARLIER)
            .replace("aaa-system", "bad-system")
            .into_bytes();
        let found = [
            found(1, EARLIER, &[&ci]),
            forged,
            found(3, EARLIER, &[&mallory]),
        ];
        let decision = decide(&found, None, &[ci.line()], 1);
        assert_eq!(taken(&decision), 1);
        assert_eq!(decision.refused.len(), 2);
    }

    #[test]
    fn nothing_older_than_what_was_accepted() {
        let ci = FileKey::new(1);
        let one = found(1, EARLIER, &[&ci]);
        let accepted = Accepted {
            serial: 2,
            issued: NOW - 3600,
            hash: hash(&found(2, EARLIER, &[&ci]).record),
            retired: Vec::new(),
        };
        let found = [one, found(2, EARLIER, &[&ci])];
        let decision = decide(&found, Some(&accepted), &[ci.line()], 1);
        assert_eq!(decision.choice, Choice::Nothing);
        assert!(decision.refused.is_empty());
    }

    #[test]
    fn another_record_under_an_accepted_serial_is_evidence() {
        let ci = FileKey::new(1);
        let accepted = Accepted {
            serial: 2,
            issued: NOW - 3600,
            hash: "sha256-other".into(),
            retired: Vec::new(),
        };
        let decision = decide(
            &[found(2, EARLIER, &[&ci])],
            Some(&accepted),
            &[ci.line()],
            1,
        );
        assert_eq!(decision.choice, Choice::Nothing);
        assert!(decision.refused[0].1.contains("signed two releases as one"));
    }

    #[test]
    fn an_unsigned_record_under_an_accepted_serial_is_noise() {
        let (ci, mallory) = (FileKey::new(1), FileKey::new(9));
        let accepted = Accepted {
            serial: 2,
            issued: NOW - 3600,
            hash: "sha256-other".into(),
            retired: Vec::new(),
        };
        for signers in [&[][..], &[&mallory]] {
            let found = [found(2, EARLIER, signers)];
            let decision = decide(&found, Some(&accepted), &[ci.line()], 1);
            assert_eq!(decision.choice, Choice::Nothing);
            assert!(decision.refused.is_empty());
        }
    }

    #[test]
    fn too_few_trusted_keys_after_a_rollback_holds() {
        let (old, new) = (FileKey::new(1), FileKey::new(2));
        let accepted = Accepted {
            serial: 1,
            issued: NOW - 3600,
            hash: String::new(),
            retired: vec![old.line()],
        };
        let found = [found(2, EARLIER, &[&old, &new])];
        let decision = decide(&found, Some(&accepted), &[old.line(), new.line()], 2);
        assert!(matches!(decision.choice, Choice::Held(why) if why.contains("only 1 of the keys")));
    }

    #[test]
    fn a_release_from_the_future_waits_and_an_older_one_goes() {
        let ci = FileKey::new(1);
        let found = [
            found(1, EARLIER, &[&ci]),
            found(2, "2027-12-16T10:00:00Z", &[&ci]),
        ];
        let decision = decide(&found, None, &[ci.line()], 1);
        assert_eq!(taken(&decision), 1);
        let decision = decide(&found[1..], None, &[ci.line()], 1);
        assert_eq!(
            decision.choice,
            Choice::Wait("release 2 is issued later than the clock says it is now".into())
        );
    }

    #[test]
    fn a_few_minutes_ahead_is_on_time() {
        let ci = FileKey::new(1);
        let decision = decide(
            &[found(1, "2026-12-16T10:04:00Z", &[&ci])],
            None,
            &[ci.line()],
            1,
        );
        assert_eq!(taken(&decision), 1);
    }

    #[test]
    fn a_clock_behind_what_runs_waits() {
        let ci = FileKey::new(1);
        let accepted = Accepted {
            serial: 1,
            issued: NOW + 86_400,
            hash: String::new(),
            retired: Vec::new(),
        };
        let decision = decide(
            &[found(2, EARLIER, &[&ci])],
            Some(&accepted),
            &[ci.line()],
            1,
        );
        assert!(matches!(decision.choice, Choice::Wait(why) if why.contains("clock")));
    }

    #[test]
    fn a_retired_key_signs_nothing() {
        let (old, new) = (FileKey::new(1), FileKey::new(2));
        let accepted = Accepted {
            serial: 1,
            issued: NOW - 3600,
            hash: String::new(),
            retired: vec![old.line()],
        };
        let found = [found(2, EARLIER, &[&old]), found(3, EARLIER, &[&new])];
        let both = [old.line(), new.line()];
        let decision = decide(&found[..1], Some(&accepted), &both, 1);
        assert_eq!(decision.choice, Choice::Nothing);
        assert_eq!(taken(&decide(&found, Some(&accepted), &both, 1)), 3);
    }

    #[test]
    fn refuses_another_repository_a_wrong_serial_and_no_system() {
        let ci = FileKey::new(1);
        let sign = |text: String| Found {
            serial: 1,
            signatures: ci.sign(text.as_bytes()),
            record: text.into_bytes(),
        };
        let base = text(1, EARLIER);
        let found = [
            sign(base.replace("acme/fleet", "acme/other")),
            sign(base.replace("serial = 1", "serial = 7")),
            sign(base.replace("[systems.cp1]", "[systems.cp2]")),
        ];
        for (found, why) in found.iter().zip([
            "is a release of `github:acme/other`, not `github:acme/fleet`",
            "says it's release 7",
            "pins no system for `cp1`",
        ]) {
            let decision = decide(std::slice::from_ref(found), None, &[ci.line()], 1);
            assert_eq!(decision.refused, [(1, why.to_owned())]);
        }
    }

    #[test]
    fn a_key_it_cant_read_is_an_error() {
        let rules = Rules {
            name: "cp1",
            repository: "github:acme/fleet",
            signed_by: &["ssh-rsa AAAA".into()],
            signatures: 1,
        };
        let error = choose(&[], None, &rules, NOW).unwrap_err();
        assert!(error.starts_with("updates.signed_by: "), "{error}");
    }
}
