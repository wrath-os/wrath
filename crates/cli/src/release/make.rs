//! `wrath release make` and `wrath release check`: writing a release into a checkout of the
//! releases branch, and saying who signed one and which machines would take it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use wrath_build::whole;
use wrath_model::Model;

use super::accept::Found;
use super::follow::Settings;
use super::halt::{self, Verdict};
use super::record::{Pinned, Release};
use super::signature::{self, Key};

/// What a configuration's machines build to, for a release.
pub(crate) struct Built {
    pub name: String,
    pub system: PathBuf,
    pub model: Model,
}

/// Writes a release of `built`, the machines of the configuration in `configuration` of
/// `repository` at `commit`, whose tree hashes to `tree`, into `dir`. A release there for the
/// same commit that nobody signed or halted yet gets these machines added; otherwise it's the next
/// serial.
pub(crate) fn make(
    dir: &Path,
    repository: &str,
    commit: &str,
    tree: &str,
    configuration: &str,
    built: &[Built],
) -> Result<ExitCode, String> {
    let releases = read_all(dir)?;
    let newest = releases.last();
    if let Some((newest, _)) = newest
        && newest.repository != repository
    {
        return Err(format!(
            "{} holds releases of `{}`, not `{repository}`",
            dir.display(),
            newest.repository
        ));
    }
    let pending = newest
        .filter(|(release, closed)| !closed && release.commit == commit && release.tree == tree);
    let mut release = match pending {
        Some((release, _)) => release.clone(),
        None => Release {
            serial: newest.map_or(1, |(release, _)| release.serial + 1),
            issued: super::follow::now(),
            repository: repository.to_owned(),
            commit: commit.to_owned(),
            tree: tree.to_owned(),
            systems: Default::default(),
        },
    };
    let before = newest
        .filter(|(newest, _)| newest.serial != release.serial)
        .or_else(|| releases.iter().rev().nth(1))
        .map(|(release, _)| release);
    for machine in built {
        let pinned = Pinned {
            configuration: configuration.to_owned(),
            system: machine.system.display().to_string(),
        };
        println!(
            "{}",
            changes(&machine.name, &pinned, before, &machine.model).join("\n")
        );
        release.systems.insert(machine.name.clone(), pinned);
    }
    let path = dir.join(format!("{}.toml", release.serial));
    whole::write(&path, release.render()).map_err(|e| format!("{}: {e}", path.display()))?;
    println!(
        "wrote {}; sign it with\n  ssh-keygen -Y sign -n {} -f KEY < {} >> {}.sig",
        path.display(),
        signature::NAMESPACE,
        path.display(),
        path.display()
    );
    Ok(ExitCode::SUCCESS)
}

/// Says who signed or halted the release at `file`, and for each machine whether it would take it,
/// by the keys and count the configuration it runs now lists: the system the release before
/// pinned for it, or this release's when there was none or it isn't here.
pub(crate) fn check(file: &Path) -> Result<ExitCode, String> {
    let (record, release) = read_release(file)?;
    let signatures = fs::read_to_string(sig_file(file)).unwrap_or_default();
    let halt = super::follow::halt_beside(file);
    let found = Found {
        serial: release.serial,
        record,
        signatures,
        halt,
    };
    let dir = file.parent().unwrap_or(Path::new("."));
    let before = read_all(dir)?
        .into_iter()
        .rfind(|(other, _)| other.serial < release.serial)
        .map(|(release, _)| release);
    let mut everyone_takes = true;
    for (name, pinned) in &release.systems {
        let before_here = before
            .as_ref()
            .and_then(|before| before.systems.get(name))
            .and_then(|pinned| model_of(&pinned.system));
        if before_here.is_none() {
            println!(
                "{name}: the system it runs now isn't here, so this goes by the keys the release \
                 itself lists, and knows nothing of keys the machine retired"
            );
        }
        let running = before_here.or_else(|| model_of(&pinned.system));
        let Some(settings) = running.as_ref().and_then(Settings::of) else {
            println!("{name}: lists no keys here to check against");
            everyone_takes = false;
            continue;
        };
        let keys: Vec<Key> = settings
            .signed_by
            .iter()
            .filter_map(|l| Key::parse(l).ok())
            .collect();
        let halting = settings.signed_by.iter().chain(&settings.halted_by);
        match halt::verdict(&found, &halting.map(String::as_str).collect::<Vec<_>>()) {
            Some(Verdict::Halted(why)) => {
                println!("{name}: passes it over, as it {why}");
                everyone_takes = false;
                continue;
            }
            Some(Verdict::Ignored(why)) => println!("{name}: it {why}"),
            None => {}
        }
        let signers = found.signers(&keys);
        let names: Vec<&str> = signers
            .iter()
            .map(|&i| comment(&settings.signed_by[i]))
            .collect();
        if signers.len() >= settings.signatures {
            println!("{name}: takes it, signed by {}", names.join(", "));
        } else {
            everyone_takes = false;
            let missing = settings.signatures - signers.len();
            let by = if names.is_empty() {
                "nobody it trusts".to_owned()
            } else {
                names.join(", ")
            };
            println!("{name}: needs {missing} more signature(s); signed by {by}");
        }
    }
    Ok(if everyone_takes {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The release at `file`, and the bytes of its record.
pub(super) fn read_release(file: &Path) -> Result<(Vec<u8>, Release), String> {
    let record = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let release = Release::parse(&String::from_utf8_lossy(&record))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    Ok((record, release))
}

/// The signatures beside a release's or a halt's file.
pub(super) fn sig_file(record: &Path) -> PathBuf {
    let mut name = record.as_os_str().to_owned();
    name.push(".sig");
    PathBuf::from(name)
}

/// What a key line calls its key: its comment, or the key itself.
pub(super) fn comment(line: &str) -> &str {
    let mut words = line.splitn(3, ' ');
    let (_, key, comment) = (words.next(), words.next(), words.next());
    comment.or(key).unwrap_or(line)
}

/// The releases in `dir`, oldest first, each with whether anyone signed or halted it.
fn read_all(dir: &Path) -> Result<Vec<(Release, bool)>, String> {
    let mut releases = Vec::new();
    for found in super::follow::found_in(dir)? {
        let text = String::from_utf8_lossy(&found.record);
        let release =
            Release::parse(&text).map_err(|e| format!("release {}: {e}", found.serial))?;
        let closed = !found.signatures.trim().is_empty() || found.halt.is_some();
        releases.push((release, closed));
    }
    releases.sort_by_key(|(release, _)| release.serial);
    Ok(releases)
}

/// The model a system was built from, when the system is here.
fn model_of(system: &str) -> Option<Model> {
    crate::read_model(&Path::new(system).join(crate::switching::MODEL)).ok()
}

/// What changes for `name` from the release `before`, as a line each: its system, and what
/// decides what it trusts, called out.
fn changes(name: &str, pinned: &Pinned, before: Option<&Release>, model: &Model) -> Vec<String> {
    let Some(old) = before.and_then(|before| before.systems.get(name)) else {
        return vec![format!("{name}: new, {}", pinned.system)];
    };
    if old.system == pinned.system {
        return vec![format!("{name}: unchanged")];
    }
    let mut lines = vec![format!("{name}: {} -> {}", old.system, pinned.system)];
    let Some(old) = model_of(&old.system) else {
        lines.push("  (the system before isn't here, so what it trusted can't be compared)".into());
        return lines;
    };
    for option in [
        "updates.signed_by",
        "updates.signatures",
        "updates.halted_by",
        "agent.allow",
        "agent.reset_signed_by",
    ] {
        if old.options.get(option) != model.options.get(option) {
            lines.push(format!("  changes `{option}`"));
        }
    }
    if old.caches != model.caches {
        lines.push("  changes the caches it trusts".into());
    }
    let recipients = |model: &Model| -> Vec<_> {
        model
            .secrets
            .values()
            .map(|secret| format!("{secret:?}"))
            .collect()
    };
    if recipients(&old) != recipients(model) {
        lines.push("  changes its secrets".into());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::super::record::tests::TREE;
    use super::*;

    #[test]
    fn a_key_is_called_by_its_comment() {
        assert_eq!(comment("ssh-ed25519 AAAA ci"), "ci");
        assert_eq!(comment("ssh-ed25519 AAAA alice at home"), "alice at home");
        assert_eq!(comment("ssh-ed25519 AAAA"), "AAAA");
    }

    #[test]
    fn signatures_sit_beside_the_record() {
        assert_eq!(
            sig_file(Path::new("/r/12.toml")),
            Path::new("/r/12.toml.sig")
        );
    }

    fn built(name: &str) -> Built {
        Built {
            name: name.into(),
            system: PathBuf::from(format!("/wrath/store/{name}-system")),
            model: Model::default(),
        }
    }

    #[test]
    fn numbers_releases_and_adds_to_one_nobody_signed() {
        let dir = tempfile::tempdir().unwrap();
        let make = |commit: &str, name: &str| {
            make(
                dir.path(),
                "path:/srv/fleet",
                commit,
                TREE,
                "",
                &[built(name)],
            )
            .unwrap()
        };
        make("c1", "cp1");
        make("c1", "cp2");
        let one = Release::parse(&fs::read_to_string(dir.path().join("1.toml")).unwrap()).unwrap();
        assert_eq!(one.systems.keys().collect::<Vec<_>>(), ["cp1", "cp2"]);

        fs::write(dir.path().join("1.toml.sig"), "signed").unwrap();
        make("c1", "cp3");
        assert!(dir.path().join("2.toml").exists());
        make("c2", "cp1");
        assert!(dir.path().join("3.toml").exists());

        // One halted before anyone signed it stays as it was, or the halt would name another.
        fs::write(dir.path().join("3.halt"), "halted").unwrap();
        make("c2", "cp2");
        assert!(dir.path().join("4.toml").exists());

        let other = make_into(dir.path(), "path:/srv/other");
        assert!(
            other
                .unwrap_err()
                .contains("holds releases of `path:/srv/fleet`")
        );
    }

    fn make_into(dir: &Path, repository: &str) -> Result<ExitCode, String> {
        make(dir, repository, "c3", TREE, "", &[built("cp1")])
    }
}
