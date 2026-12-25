//! `wrath machines`: the machines a configuration with roles lists in `machines.toml`, and the
//! ones waiting to be. A machine that boots an installer joins the starmole network with an
//! enrolment invite, which names it `pending-` and its node id; accepting one gives it a name and
//! a role in `machines.toml`, with the firmware UUID it was accepted on, and `install --host`
//! then installs it.

use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use wrath_build::whole;

use crate::attest::{self, Claim, Seen, Tpm2};
use crate::host::Remote;
use crate::machine::{self, Listed};
use crate::reset::{Kind, Request};

const MACHINES: &str = "machines.toml";

/// The start of the names starmole gives machines that joined with an enrolment invite made with
/// `--prefix pending`.
pub(crate) const PENDING: &str = "pending-";
/// The tag an enrolment invite made with `--tags pending` gives each machine.
const PENDING_TAG: &str = "pending";

/// How long each pending machine gets to answer. Its TPM makes two keys meanwhile, which takes some
/// of them many seconds.
const PATIENCE: Duration = Duration::from_secs(60);

/// Lists the pending machines the local starmole knows, each with its hardware in a line and the
/// machine in `machines.toml` it is: proved by its TPM, or only looking like it by its UUID.
pub fn pending(config: &Path, tpm2: Tpm2) -> Result<ExitCode, String> {
    let pending = pending_names(&known()?);
    if pending.is_empty() {
        println!(
            "no pending machines; a machine shows here once it joins with an invite made with \
             `starmole invite --uses N --prefix pending --tags pending`"
        );
        return Ok(ExitCode::SUCCESS);
    }
    let listed = machine::all_listed(config);
    let now = now();
    let names: Vec<String> = pending.iter().map(|(name, _)| name.clone()).collect();
    let answers = crate::host::ask_each(&names, PATIENCE, ask);
    for ((name, seen), answer) in pending.into_iter().zip(answers) {
        let seen = seen.map_or("never seen".to_owned(), |seen| {
            format!("seen {} ago", ago(now.saturating_sub(seen)))
        });
        let what = answer.and_then(|(hardware, claim)| {
            let proves = || {
                let claim = claim.as_ref().expect("a digest is claimed");
                attest::proves(&Remote::through_starmole(&name)?.quietly(), claim, tpm2)
            };
            let digest = claim.as_ref().map(|claim| claim.digest.as_str());
            let seen = match attest::seen(&listed, digest, uuid(&hardware), proves)? {
                Seen::Unknown => String::new(),
                seen => format!(", {seen}"),
            };
            Ok(format!("{}{seen}", describe(&hardware)))
        });
        let what = what.unwrap_or_else(|why| format!("no facts: {why}"));
        println!("{name}  {seen}  {what}");
    }
    Ok(ExitCode::SUCCESS)
}

/// The hardware the pending machine `name` reports, and what it claims of its TPM.
fn ask(name: &str) -> Result<(Value, Option<Claim>), String> {
    let remote = Remote::through_starmole(name)?.quietly();
    Ok((remote.hardware()?, attest::claim(&remote)))
}

/// How a machine being accepted gets its hardware profile.
pub enum Hardware<'a> {
    /// The one given with `--hardware`.
    Given(&'a str),
    /// The configuration names one for every machine.
    Named,
    /// One of its own, made from its inventory.
    Made(&'a dyn Fn(&Value) -> Result<String, String>),
}

/// Gives the machine reached as `host` the name `name` in `machines.toml`, with `role` (needed
/// when the configuration has several), its `hardware`, and the firmware UUID its agent reports,
/// with its TPM's endorsement key once it proves it has that TPM. Nothing changes in the network:
/// installing it is what makes its key one to trust.
pub fn accept(
    config: &Path,
    host: &str,
    name: &str,
    role: Option<&str>,
    hardware: Hardware,
    roles: &[String],
    tpm2: Tpm2,
) -> Result<ExitCode, String> {
    let role = match (role, roles) {
        (Some(role), _) if roles.iter().any(|known| known == role) => role,
        (Some(role), _) => {
            return Err(format!(
                "there's no role `{role}`; the roles are {}",
                roles.join(", ")
            ));
        }
        (None, [only]) => only.as_str(),
        (None, []) => {
            return Err("the configuration has no roles, so it lists no machines; \
                        `machines.toml` is for configurations with `roles/`"
                .to_owned());
        }
        (None, _) => {
            return Err(format!(
                "the configuration has the roles {}; say which with `--role`",
                roles.join(", ")
            ));
        }
    };
    // It names a file in `hardware/` too.
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return Err(format!("`{name}` can't be a machine's name"));
    }
    let remote = reach(host)?.quietly();
    let facts = remote.hardware()?;
    let uuid = uuid(&facts);
    let listed = machine::all_listed(config);
    if let Some(uuid) = uuid
        && let Some(other) = listed_as(&listed, uuid)
            .map(|other| other.name.as_str())
            .filter(|other| *other != name)
    {
        return Err(format!(
            "{host} has the UUID {uuid}, which `machines.toml` gives {other}; remove {other} \
             first with `wrath machines remove {other}` if it's the same machine"
        ));
    }
    let claim = attest::claim(&remote);
    if let Some(claim) = &claim {
        if let Some(other) = listed
            .iter()
            .find(|l| l.name != name && l.tpm.as_deref() == Some(claim.digest.as_str()))
        {
            return Err(format!(
                "{host} has the TPM `machines.toml` gives {other}; remove {other} first with \
                 `wrath machines remove {other}` if it's the same machine",
                other = other.name
            ));
        }
        if !attest::proves(&remote, claim, tpm2)? {
            return Err(format!(
                "{host} reports a TPM it couldn't prove it has; nothing was written"
            ));
        }
    }
    let file = config.join(MACHINES);
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    let entry = Entry {
        name,
        role,
        hardware: match hardware {
            Hardware::Given(profile) => Some(profile),
            Hardware::Named => None,
            Hardware::Made(_) => Some(name),
        },
        uuid,
        tpm: claim.as_ref().map(|claim| claim.digest.as_str()),
    };
    let text = with_entry(&text, &entry)?;
    if let Hardware::Made(make) = hardware {
        keep_profile(config, name, &|| make(&facts))?;
    }
    whole::write(&file, &text).map_err(|e| format!("{}: {e}", file.display()))?;
    println!(
        "{host} is {name} in {}: {}",
        file.display(),
        describe(&facts)
    );
    if claim.is_some() {
        println!("it proved it has the TPM it reports, which `machines pending` knows it by");
    }
    if uuid.is_none() {
        println!("its firmware gives no UUID, so `install --host` needs `--name {name}`");
    }
    println!("commit it, then install it with `wrath install --host {host}`");
    Ok(ExitCode::SUCCESS)
}

/// Writes the hardware profile `make` gives for the machine `name` with the configuration, so what
/// builds for the machine later has it too. One that's there already stays, as someone may have
/// changed it.
fn keep_profile(
    config: &Path,
    name: &str,
    make: &dyn Fn() -> Result<String, String>,
) -> Result<(), String> {
    let dir = config.join("hardware");
    let file = dir.join(format!("{name}.toml"));
    if file.exists() {
        println!("its hardware is {}, as it was", file.display());
        return Ok(());
    }
    let made = make()?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    whole::write(&file, made).map_err(|e| format!("{}: {e}", file.display()))?;
    println!(
        "its hardware is {}, made from what it reports",
        file.display()
    );
    Ok(())
}

/// Revokes the starmole key that has `name`, unless `keep_key`, and takes the machine out of
/// `machines.toml`. A key starmole can't revoke leaves the entry as it is.
pub fn remove(config: &Path, name: &str, keep_key: bool) -> Result<ExitCode, String> {
    let file = config.join(MACHINES);
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let text = without_entry(&text, name)?;
    if !keep_key {
        let starmole = crate::host::starmole();
        let revoked = Command::new(&starmole[0])
            .args(&starmole[1..])
            .args(["revoke", name])
            .status()
            .map_err(|e| format!("cannot run starmole: {e}"))?;
        if !revoked.success() {
            return Err(format!(
                "starmole didn't revoke {name}'s key, so it stays in `machines.toml`; run this \
                 where the network key is, or give `--keep-key` for a machine starmole doesn't \
                 know"
            ));
        }
    }
    whole::write(&file, &text).map_err(|e| format!("{}: {e}", file.display()))?;
    println!("{name} is out of {}; commit it", file.display());
    Ok(ExitCode::SUCCESS)
}

/// How `machines reset` and `remove --wipe` ask a machine to erase its disks.
pub struct Resetting<'a> {
    kind: Kind,
    clean: bool,
    /// Base installs the system the machine runs, instead of waiting as a pending machine.
    install: bool,
    /// The SSH key the request is signed with.
    key: &'a Path,
    yes: bool,
}

impl<'a> Resetting<'a> {
    pub fn reset(key: &'a Path, clean: bool, install: bool, yes: bool) -> Self {
        Resetting {
            kind: Kind::Reset,
            clean,
            install,
            key,
            yes,
        }
    }

    pub fn wipe(key: &'a Path, yes: bool) -> Self {
        Resetting {
            kind: Kind::Wipe,
            clean: false,
            install: false,
            key,
            yes,
        }
    }
}

/// Asks the machine reached as `host` to erase its data disks through base, with a request
/// signed here naming it by its name, node id and firmware UUID, for minutes. A reset comes back
/// as a pending machine with a single-use invite made here, which `install --host` installs, or
/// with `install` base installs the system it runs now, which signs in by itself; a wipe erases
/// the identity sealed to its TPM too, and powers off. Whether it was asked: no when the question
/// was declined.
pub fn reset(config: &Path, host: &str, how: &Resetting) -> Result<bool, String> {
    let remote = reach(host)?;
    let identity = remote.identity()?;
    let name = identity
        .name
        .clone()
        .ok_or_else(|| format!("{host} says no name to sign a request for"))?;
    if let Some(listed) = machine::listed(config, &name)
        && let (Some(listed), Some(reported)) = (&listed.uuid, &identity.uuid)
        && listed != reported
    {
        return Err(format!(
            "{host} says it's {name}, whose firmware UUID `machines.toml` gives as {listed}, and \
             reports {reported}; nothing was asked of it"
        ));
    }
    let system = if how.install {
        let missing = || format!("{host} says no system it runs, for base to install again");
        Some(identity.running.ok_or_else(missing)?)
    } else {
        None
    };
    let what = match how.kind {
        Kind::Reset if system.is_some() => "erasing its data disks and installing what it runs",
        Kind::Reset => "erasing its data disks to install it again",
        Kind::Wipe => "erasing its disks and its identity, and powering it off",
    };
    let question = format!(
        "{} {name} (node {}, firmware UUID {}), {what}?",
        how.kind.as_str(),
        identity.node.as_deref().unwrap_or("none"),
        identity.uuid.as_deref().unwrap_or("none"),
    );
    if !crate::generations::confirmed(how.yes, &question)? {
        println!("nothing changed");
        return Ok(false);
    }
    let request = Request {
        kind: how.kind.as_str().to_owned(),
        name: name.clone(),
        node: identity.node,
        uuid: identity.uuid,
        system: system.clone(),
        clean: how.clean,
        expires: crate::release::follow::now() + crate::reset::LASTS,
        nonce: crate::agent::operation::new_id(),
    };
    let text = request.text();
    let signature = crate::reset::sign(&text, how.key)?;
    let invite = match how.kind {
        Kind::Reset if system.is_none() => pending_invite(),
        _ => None,
    };
    remote.reset(&text, &signature, invite.as_deref())?;
    match how.kind {
        Kind::Reset if system.is_some() => println!(
            "{name} boots base, which erases its data disks, installs what it ran and reboots; \
             it signs in as {name} once it's up"
        ),
        Kind::Reset if invite.is_some() => println!(
            "{name} boots base, which erases its data disks and joins as a pending machine; \
             install it again with `wrath install --host pending-...`"
        ),
        Kind::Reset => println!(
            "{name} boots base, which erases its data disks; install it again with `wrath \
             install --host` as SSH reaches it"
        ),
        Kind::Wipe => println!("{name} boots base, which erases its disks and powers off"),
    }
    Ok(true)
}

/// A single-use enrolment invite from the local starmole, which base joins with as a pending
/// machine. Without one, base is reached as SSH reaches it, and that's said.
fn pending_invite() -> Option<String> {
    let starmole = crate::host::starmole();
    let made = wrath_build::process::output(
        Command::new(&starmole[0]).args(&starmole[1..]).args([
            "invite",
            "--uses",
            "1",
            "--prefix",
            "pending",
            "--tags",
            PENDING_TAG,
            "--renew-until",
            "7d",
        ]),
        "starmole made no invite",
    );
    match made {
        Ok(invite) => Some(String::from_utf8_lossy(&invite).trim().to_owned()),
        Err(e) => {
            crate::style::warning(&format!(
                "{e}, so base won't join starmole; reach it as SSH does"
            ));
            None
        }
    }
}

/// The machine reached as `host`: through starmole alone when it's pending, which has no SSH to
/// fall back on.
pub fn reach(host: &str) -> Result<Remote, String> {
    if host.starts_with(PENDING) {
        Remote::through_starmole(host)
    } else {
        Remote::new(host)
    }
}

/// The machine `machines.toml` in `config` lists that `remote` is: the one whose TPM it proves it
/// has, or else the one with the firmware UUID it reports. A machine that claims a listed TPM and
/// can't prove it, or has a listed UUID with another TPM, is refused.
pub fn listed_for(config: &Path, remote: &Remote, tpm2: Tpm2) -> Result<Option<String>, String> {
    let hardware = remote.hardware()?;
    let listed = machine::all_listed(config);
    match attest::which(&listed, remote, &hardware, tpm2)? {
        Seen::Is(name) | Seen::LooksLike(name) => Ok(Some(name.to_owned())),
        Seen::Unknown => Ok(None),
        seen => Err(format!(
            "the machine {seen}; nothing was installed, and `--name` installs it anyway"
        )),
    }
}

/// The machines `starmole status --json` lists as pending, each with when it was last seen: named
/// `pending-` and with the tag `pending`, the way an enrolment invite makes them. A starmole
/// before 0.3.4 says no tags, and then the name alone has to do.
fn pending_names(status: &Value) -> Vec<(String, Option<u64>)> {
    let peers = status["peers"].as_array().into_iter().flatten();
    let mut pending: Vec<(String, Option<u64>)> = peers
        .filter_map(|peer| {
            let name = peer["name"].as_str()?;
            // Neither proves anything: whoever may issue such a name can make one up. The
            // hardware the machine reports is what's checked.
            let tagged = match peer["tags"].as_array() {
                Some(tags) => tags.iter().any(|tag| tag == PENDING_TAG),
                None => true,
            };
            (name.starts_with(PENDING) && tagged)
                .then(|| (name.to_owned(), peer["last_seen"].as_u64()))
        })
        .collect();
    pending.sort();
    pending.dedup_by(|a, b| a.0 == b.0);
    pending
}

/// What the local starmole says of the machines it knows: `status --json`.
pub(crate) fn known() -> Result<Value, String> {
    let starmole = crate::host::starmole();
    let status = wrath_build::process::output(
        Command::new(&starmole[0])
            .args(&starmole[1..])
            .args(["status", "--json"])
            .stdin(Stdio::null()),
        "`starmole status` failed",
    )?;
    serde_json::from_slice(&status).map_err(|e| format!("`starmole status --json` isn't JSON: {e}"))
}

/// The firmware UUID in a hardware inventory. Boards that leave it unset say all zeros or all
/// `f`, which every one of them shares, so that's none.
pub(crate) fn uuid(hardware: &Value) -> Option<&str> {
    hardware["system"]["uuid"].as_str().filter(|uuid| {
        let digits = || uuid.chars().filter(|c| *c != '-');
        digits().next().is_some()
            && !digits().all(|c| c == '0')
            && !digits().all(|c| c.eq_ignore_ascii_case(&'f'))
    })
}

/// The machine `machines.toml` gives `uuid`.
pub(crate) fn listed_as<'a>(listed: &'a [Listed], uuid: &str) -> Option<&'a Listed> {
    listed.iter().find(|listed| {
        listed
            .uuid
            .as_deref()
            .is_some_and(|known| known.eq_ignore_ascii_case(uuid))
    })
}

/// What a hardware inventory says the machine is, in a few words.
fn describe(hardware: &Value) -> String {
    let system = &hardware["system"];
    let text = |key: &str| system[key].as_str().filter(|text| !text.is_empty());
    let mut words: Vec<String> = [text("vendor"), text("model")]
        .into_iter()
        .flatten()
        .map(str::to_owned)
        .collect();
    if words.is_empty() {
        words.push("hardware unknown".to_owned());
    }
    if let Some(serial) = text("serial") {
        words.push(format!("serial {serial}"));
    }
    words.push(uuid(hardware).map_or("no uuid".to_owned(), |uuid| format!("uuid {uuid}")));
    words.join(" ")
}

/// The time, in seconds since 1970, as starmole says when it last saw a machine.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A duration in seconds, roughly, as a person says it.
pub(crate) fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

/// A machine's entry, as `accept` writes it.
struct Entry<'a> {
    name: &'a str,
    role: &'a str,
    hardware: Option<&'a str>,
    uuid: Option<&'a str>,
    tpm: Option<&'a str>,
}

/// `text`, a `machines.toml`, with `entry` added, keeping everything else as it's written.
fn with_entry(text: &str, entry: &Entry) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("`machines.toml` isn't valid TOML: {e}"))?;
    if doc.contains_key(entry.name) {
        return Err(format!(
            "`machines.toml` has {} already; remove it first with `wrath machines remove {}`",
            entry.name, entry.name
        ));
    }
    let mut table = toml_edit::InlineTable::new();
    table.insert("role", entry.role.into());
    if let Some(hardware) = entry.hardware {
        table.insert(wrath_eval::HARDWARE, hardware.into());
    }
    if let Some(uuid) = entry.uuid {
        table.insert(wrath_eval::UUID, uuid.into());
    }
    if let Some(tpm) = entry.tpm {
        table.insert(wrath_eval::TPM, tpm.into());
    }
    doc.insert(entry.name, toml_edit::value(table));
    Ok(doc.to_string())
}

/// `text`, a `machines.toml`, without the machine `name`.
fn without_entry(text: &str, name: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("`machines.toml` isn't valid TOML: {e}"))?;
    if doc.remove(name).is_none() {
        return Err(format!("`machines.toml` has no {name}"));
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pending_machines_are_the_members_named_pending_each_once() {
        let status = json!({ "node": "aa", "peers": [
            { "name": "n1", "node": "11", "last_seen": 10 },
            { "name": "pending-3f9a12bc04", "node": "3f", "last_seen": 20 },
            { "name": "pending-0a1b2c3d4e", "node": "0a", "last_seen": null },
            { "name": "pending-3f9a12bc04", "node": "3f", "last_seen": 20 },
        ]});
        assert_eq!(
            pending_names(&status),
            vec![
                ("pending-0a1b2c3d4e".to_owned(), None),
                ("pending-3f9a12bc04".to_owned(), Some(20)),
            ]
        );
        // Where starmole says tags, a pending machine has the tag too.
        let status = json!({ "peers": [
            { "name": "pending-3f9a12bc04", "tags": ["pending"], "last_seen": 20 },
            { "name": "pending-lookalike", "tags": ["worker"], "last_seen": 20 },
            { "name": "pending-0a1b2c3d4e", "tags": [], "last_seen": 20 },
        ]});
        assert_eq!(
            pending_names(&status),
            vec![("pending-3f9a12bc04".to_owned(), Some(20))]
        );
    }

    #[test]
    fn a_machine_is_described_by_its_firmware_and_matched_by_its_uuid() {
        let hardware = json!({ "system": {
            "vendor": "Dell Inc.", "model": "PowerEdge R650", "serial": "7XK2",
            "uuid": "4C4C4544-0042",
        }});
        assert_eq!(
            describe(&hardware),
            "Dell Inc. PowerEdge R650 serial 7XK2 uuid 4C4C4544-0042"
        );
        assert_eq!(describe(&json!({})), "hardware unknown no uuid");
        for unset in [
            "00000000-0000-0000-0000-000000000000",
            "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
            "",
        ] {
            assert_eq!(
                uuid(&json!({ "system": { "uuid": unset } })),
                None,
                "{unset}"
            );
        }
        let listed = |name: &str, uuid: Option<&str>| Listed {
            name: name.into(),
            role: "worker".into(),
            hardware: None,
            uuid: uuid.map(str::to_owned),
            tpm: None,
            values: Default::default(),
        };
        let listed = [listed("n1", None), listed("n2", Some("4c4c4544-0042"))];
        assert_eq!(
            listed_as(&listed, uuid(&hardware).unwrap()).map(|l| l.name.as_str()),
            Some("n2")
        );
        assert!(listed_as(&listed, "other").is_none());
    }

    #[test]
    fn accepting_adds_an_entry_and_keeps_the_rest_as_written() {
        let text = "# The lab.\nn1 = { role = \"control-plane\" }\n";
        let entry = Entry {
            name: "n2",
            role: "worker",
            hardware: Some("server"),
            uuid: Some("4c4c4544-0042"),
            tpm: Some("sha256:9f"),
        };
        assert_eq!(
            with_entry(text, &entry).unwrap(),
            "# The lab.\nn1 = { role = \"control-plane\" }\n\
             n2 = { role = \"worker\", hardware = \"server\", uuid = \"4c4c4544-0042\", \
             tpm = \"sha256:9f\" }\n"
        );
        let taken = Entry {
            name: "n1",
            ..entry
        };
        assert!(
            with_entry(text, &taken)
                .unwrap_err()
                .contains("has n1 already")
        );
    }

    #[test]
    fn a_profile_is_kept_with_the_configuration_and_one_already_there_stays() {
        let config = tempfile::tempdir().unwrap();
        let read = || std::fs::read_to_string(config.path().join("hardware/n1.toml"));
        let fails = || Err("no facts".to_owned());
        assert!(keep_profile(config.path(), "n1", &fails).is_err());
        assert!(read().is_err());
        for made in ["first", "second"] {
            keep_profile(config.path(), "n1", &|| Ok(made.to_owned())).unwrap();
            assert_eq!(read().unwrap(), "first");
        }
    }

    #[test]
    fn removing_takes_out_only_that_entry() {
        let text = "n1 = { role = \"cp\" }\n# workers\nn2 = { role = \"worker\" }\n";
        assert_eq!(
            without_entry(text, "n1").unwrap(),
            "# workers\nn2 = { role = \"worker\" }\n"
        );
        assert_eq!(
            without_entry(text, "n3"),
            Err("`machines.toml` has no n3".to_owned())
        );
    }

    #[test]
    fn ages_read_as_a_person_says_them() {
        assert_eq!(ago(42), "42s");
        assert_eq!(ago(600), "10m");
        assert_eq!(ago(7200), "2h");
        assert_eq!(ago(200_000), "2d");
    }
}
