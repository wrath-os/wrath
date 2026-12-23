//! `wrath release make` and `wrath release check`: writing a release into a checkout of the
//! releases branch, and saying who signed one and which machines would take it.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use wrath_build::whole;
use wrath_eval::Value;
use wrath_model::Model;

use super::accept::Found;
use super::follow::{Settings, listed};
use super::halt::{self, Verdict};
use super::record::{Pinned, Release};
use super::signature::{self, Key};

/// What's said first of an urgent release.
const URGENT: &str = "urgent: machines take it at once, without waiting for each other";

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
    urgent: bool,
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
            urgent: false,
            systems: Default::default(),
        },
    };
    release.urgent |= urgent;
    if release.urgent {
        println!("{URGENT}");
    }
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
    let models = models(built, &release);
    waiting(built, &release, &models)?;
    if let Some(before) = before.filter(|_| !release.urgent) {
        still_waiting(before, &release, &models)?;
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

type Models<'a> = BTreeMap<&'a str, Cow<'a, Model>>;

/// The configurations of the machines of `release`, those in `built` and the others whose systems
/// are here.
fn models<'a>(built: &'a [Built], release: &'a Release) -> Models<'a> {
    let model = |name: &str, pinned: &Pinned| {
        let here = built.iter().find(|machine| machine.name == name);
        here.map(|machine| Cow::Borrowed(&machine.model))
            .or_else(|| model_of(&pinned.system).map(Cow::Owned))
    };
    (release.systems.iter())
        .filter_map(|(name, pinned)| Some((name.as_str(), model(name, pinned)?)))
        .collect()
}

/// Refuses what would keep a machine of `built` waiting for good, as far as it shows here: in
/// `updates.after`, a name `release` has no system for, a machine that never calls a release good
/// or lets nobody ask, and machines that wait for each other.
fn waiting(built: &[Built], release: &Release, models: &Models) -> Result<(), String> {
    let after = |name: &str| {
        let model = models.get(name);
        model.map_or_else(Vec::new, |model| listed(model, "updates.after"))
    };
    for machine in built {
        let name = &machine.name;
        for first in after(name) {
            let wrong = match models.get(first.as_str()) {
                Some(model) => refuses_to_say(model),
                None if release.systems.contains_key(&first) => None,
                None => Some(
                    "which the release has no system for; when it's in another configuration, \
                     make the release for that one first",
                ),
            };
            if let Some(wrong) = wrong {
                return Err(format!("{name} waits for {first}, {wrong}"));
            }
        }
        // Every way from it to those it waits for, those they wait for and so on.
        let mut seen = BTreeSet::new();
        let mut ways = vec![vec![name.clone()]];
        while let Some(way) = ways.pop() {
            for next in after(&way[way.len() - 1]) {
                let mut way = way.clone();
                way.push(next.clone());
                if next == *name {
                    return Err(format!(
                        "{name} waits for itself in `updates.after`: {}",
                        way.join(" -> ")
                    ));
                }
                if seen.insert(next) {
                    ways.push(way);
                }
            }
        }
    }
    Ok(())
}

/// Refuses `release` when a machine that runs the release `before` would wait for good to take it:
/// it still asks the machines `updates.after` named then, and most of them would no longer call a
/// release good.
fn still_waiting(before: &Release, release: &Release, models: &Models) -> Result<(), String> {
    // Machines of a configuration the release isn't made for yet may still come.
    let made = |name: &str| {
        before.systems.get(name).is_none_or(|old| {
            (release.systems.values()).any(|new| new.configuration == old.configuration)
        })
    };
    let answers = |name: &String| match models.get(name.as_str()) {
        Some(model) => refuses_to_say(model).is_none(),
        None => release.systems.contains_key(name) || !made(name),
    };
    for (name, old) in &before.systems {
        if !release.systems.contains_key(name) && made(name) {
            continue;
        }
        let Some(model) = model_of(&old.system) else {
            continue;
        };
        let after = listed(&model, "updates.after");
        let (stay, gone): (Vec<_>, Vec<_>) = after.into_iter().partition(answers);
        if !gone.is_empty() && stay.len() <= gone.len() {
            return Err(format!(
                "{name} waits for {} until it has taken this release, which stops too many of \
                 them from calling one good; change its `updates.after` in a release of its own \
                 first, or make this one with `--urgent`",
                gone.join(", ")
            ));
        }
    }
    Ok(())
}

/// Why `model` would never tell another machine that a release is good.
fn refuses_to_say(model: &Model) -> Option<&'static str> {
    if !model.options.contains_key("updates.soak") {
        Some("which has no `updates.soak`, so it never calls a release good")
    } else if !lets_ask(model) {
        Some("whose agent lets no other machine ask for `get:release`")
    } else {
        None
    }
}

/// Whether some rule of `model` lets a caller on another machine read what it says of releases.
fn lets_ask(model: &Model) -> bool {
    let option = |name: &str| model.options.get(name);
    let hidden = matches!(option("agent.expose"), Some(Value::Str(at)) if at != "remote");
    if hidden || !matches!(option("services.starmole.enable"), Some(Value::Bool(true))) {
        return false;
    }
    let Some(Value::List(rules)) = option("agent.allow") else {
        return false;
    };
    rules.iter().any(|rule| {
        let Value::Table(rule) = rule else {
            return false;
        };
        let elsewhere = matches!(
            rule.get("from"), Some(Value::Str(from)) if !from.starts_with("local")
        );
        let says = |verb: &Value| matches!(verb, Value::Str(v) if v == "*" || v == "get:release");
        elsewhere && matches!(rule.get("verbs"), Some(Value::List(verbs)) if verbs.iter().any(says))
    })
}

/// Says who signed or halted the release at `file`, and for each machine whether it would take it,
/// by the keys and count the configuration it runs now lists: the system the release before
/// pinned for it, or this release's when there was none or it isn't here.
pub(crate) fn check(file: &Path) -> Result<ExitCode, String> {
    let (record, release) = read_release(file)?;
    if release.urgent {
        println!("{URGENT}");
    }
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
    use super::super::record::tests::{TREE, text};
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
                false,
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
        make(dir, repository, "c3", TREE, "", false, &[built("cp1")])
    }

    #[test]
    fn an_urgent_release_stays_urgent_as_machines_are_added() {
        let dir = tempfile::tempdir().unwrap();
        for (name, urgent) in [("cp1", true), ("cp2", false)] {
            let (dir, built) = (dir.path(), [built(name)]);
            make(dir, "path:/srv/fleet", "c1", TREE, "", urgent, &built).unwrap();
        }
        let text = fs::read_to_string(dir.path().join("1.toml")).unwrap();
        let one = Release::parse(&text).unwrap();
        assert!(one.urgent && one.systems.len() == 2);
    }

    /// A machine that waits for those in `after`, and goes first with `soak`, letting others ask
    /// with `asks`.
    fn waits_for(name: &str, after: &[&str], soak: bool, asks: Option<&str>) -> Built {
        let mut built = built(name);
        let text = |text: &str| Value::Str(text.to_owned());
        let options = &mut built.model.options;
        let after = after.iter().map(|name| text(name)).collect();
        options.insert("updates.after".into(), Value::List(after));
        if soak {
            options.insert("updates.soak".into(), text("2h"));
        }
        if let Some(verb) = asks {
            let rule = [
                ("from".to_owned(), text("tag:prod")),
                ("verbs".to_owned(), Value::List(vec![text(verb)])),
            ];
            let rules = vec![Value::Table(rule.into())];
            options.insert("agent.allow".into(), Value::List(rules));
            options.insert("services.starmole.enable".into(), Value::Bool(true));
        }
        built
    }

    /// A release of `built`, and of `cp1`, whose system isn't here.
    fn release_of(built: &[Built]) -> Release {
        let mut release = Release::parse(&text(1, "2026-12-16T10:00:00Z")).unwrap();
        for machine in built {
            let pinned = Pinned {
                configuration: String::new(),
                system: machine.system.display().to_string(),
            };
            release.systems.insert(machine.name.clone(), pinned);
        }
        release
    }

    #[test]
    fn machines_that_would_wait_for_good_are_refused() {
        let refused = |built: &[Built]| {
            let release = release_of(built);
            waiting(built, &release, &models(built, &release)).err()
        };
        let asks = Some("get:release");
        let test = |name| waits_for(name, &[], true, asks);
        let prod = |after: &[&str]| waits_for("prod", after, false, None);
        assert_eq!(refused(&[test("a"), test("b"), prod(&["a", "b"])]), None);
        // In another configuration, whose system isn't here to look at.
        assert_eq!(refused(&[prod(&["cp1"])]), None);

        let why = refused(&[test("a"), prod(&["a", "c"])]).unwrap();
        assert!(why.starts_with("prod waits for c, which the release has no system for"));
        let why = refused(&[waits_for("a", &[], false, asks), prod(&["a"])]).unwrap();
        assert!(why.ends_with("which has no `updates.soak`, so it never calls a release good"));
        for asks in [None, Some("status")] {
            let why = refused(&[waits_for("a", &[], true, asks), prod(&["a"])]).unwrap();
            assert!(why.contains("lets no other machine ask"), "{why}");
        }
        let everything = waits_for("a", &[], true, Some("*"));
        assert_eq!(refused(&[everything, prod(&["a"])]), None);
        for (option, value) in [
            ("agent.expose", Value::Str("local".into())),
            ("services.starmole.enable", Value::Bool(false)),
        ] {
            let mut hidden = test("a");
            hidden.model.options.insert(option.into(), value);
            let why = refused(&[hidden, prod(&["a"])]).unwrap();
            assert!(why.contains("lets no other machine ask"), "{why}");
        }
        let circle = [
            waits_for("a", &["b"], true, asks),
            waits_for("b", &["c"], true, asks),
            waits_for("c", &["a"], true, asks),
        ];
        let why = refused(&circle).unwrap();
        assert_eq!(
            why,
            "a waits for itself in `updates.after`: a -> b -> c -> a"
        );
        assert!(refused(&[waits_for("a", &["a"], true, asks)]).is_some());
    }

    #[test]
    fn a_release_that_would_leave_the_one_before_waiting_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let asks = Some("get:release");
        let test = |name, soak| waits_for(name, &[], soak, asks);
        // The one before is read from its system.
        let mut prod = waits_for("prod", &["a", "b", "c"], false, None);
        prod.system = dir.path().to_owned();
        let model = dir.path().join(crate::switching::MODEL);
        fs::create_dir_all(model.parent().unwrap()).unwrap();
        fs::write(&model, prod.model.canonical()).unwrap();
        let before = release_of(&[test("a", true), test("b", true), test("c", true), prod]);
        let refused = |new: &[Built]| {
            let release = release_of(new);
            still_waiting(&before, &release, &models(new, &release)).err()
        };

        let after = |names: &[&str]| waits_for("prod", names, false, None);
        let (a, b, c) = (test("a", true), test("b", true), test("c", false));
        assert_eq!(refused(&[a, b, c, after(&["a", "b"])]), None);
        let (a, b, c) = (test("a", true), test("b", false), test("c", false));
        let why = refused(&[a, b, c, after(&["a"])]).unwrap();
        assert!(why.starts_with("prod waits for b, c until"), "{why}");
        // Gone from the fleet, and prod with them.
        assert!(refused(&[test("a", true), after(&["a"])]).is_some());
        assert_eq!(refused(&[test("a", true)]), None);
    }
}
