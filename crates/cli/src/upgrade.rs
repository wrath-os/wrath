//! Automatic upgrades, which `wrath-upgrade.timer` runs as `wrath apply --automatic`: the
//! newest commit of what the machine follows, switched to now or at the next boot as the
//! configuration's `updates.switch` says, whatever the running system came from. Each run's
//! outcome is kept for `status`, and a failure is also shown as people log in.

use std::path::Path;
use std::process::ExitCode;

use serde_json::json;
use wrath_build::whole;
use wrath_model::{Model, Tier};

use crate::config_from::ConfigFrom;

/// Where the machine at `root` keeps the outcome of the last automatic upgrade.
const OUTCOME: &str = "wrath/system/upgrade.json";

/// The subject of what logins show about automatic upgrades.
const NOTICE: &str = "upgrade";

/// What an automatic upgrade does once it has the new system, as `updates.switch` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Switch now when every change takes effect live or at the next login, else at boot.
    Auto,
    Now,
    Boot,
}

/// The mode `model` asks automatic upgrades for.
pub fn mode(model: &Model) -> Mode {
    match model.options.get("updates.switch") {
        Some(wrath_eval::Value::Str(mode)) if mode == "now" => Mode::Now,
        Some(wrath_eval::Value::Str(mode)) if mode == "boot" => Mode::Boot,
        _ => Mode::Auto,
    }
}

/// Whether automatic upgrades to `model` may build what no cache has, as `updates.build` says.
pub fn builds(model: &Model) -> bool {
    !matches!(
        model.options.get("updates.build"),
        Some(wrath_eval::Value::Bool(false))
    )
}

/// Whether the machine reboots for automatic upgrades to `model` that wait for a boot, as
/// `updates.reboot` says.
pub fn reboots(model: &Model) -> bool {
    matches!(
        model.options.get("updates.reboot"),
        Some(wrath_eval::Value::Bool(true))
    )
}

/// Why this automatic upgrade waited or was held, which [`finish`] keeps.
static WAITED: std::sync::OnceLock<(Kind, String)> = std::sync::OnceLock::new();

/// Leaves this automatic upgrade for a later run, as it would build `builds`, such as
/// `build 2 (jq; 1 built with it)`, and building is left to a cache.
pub fn wait(builds: &str) -> ExitCode {
    let why = format!("it would {builds}, and `updates.build` is off, so it waits for a cache");
    println!("not upgrading yet: {why}");
    let _ = WAITED.set((Kind::Waiting, why));
    ExitCode::SUCCESS
}

/// What `model` trusts that `running` doesn't: each cache that's new or moved, and each key it
/// starts trusting, as `cache wrath (https://...)` and `key wrath-1:... for wrath`. A key
/// decides what the machine runs without building it, so a new one waits for a person.
pub fn new_trust(running: &Model, model: &Model) -> Vec<String> {
    let mut trusts = Vec::new();
    for (name, cache) in &model.caches {
        let before = running.caches.get(name);
        if before.is_none_or(|before| before.url != cache.url) {
            trusts.push(format!("cache {name} ({})", cache.url));
        }
        let known = |key: &String| before.is_some_and(|before| before.keys.contains(key));
        let keys = cache.keys.iter().filter(|key| !known(key));
        trusts.extend(keys.map(|key| format!("key {key} for {name}")));
    }
    trusts
}

/// Leaves this automatic upgrade for its unit to try again soon, as a module's guard says not to
/// go on yet, and `why`.
pub fn not_yet(why: String) -> ExitCode {
    println!("not upgrading yet: {why}");
    let _ = WAITED.set((Kind::Waiting, why));
    ExitCode::from(crate::guard::NOT_YET)
}

/// Holds this automatic upgrade until someone applies it, and logins show `why`.
pub fn hold(why: &str) -> ExitCode {
    let why = format!("{why}; `wrath apply` by hand shows the plan and asks");
    println!("not upgrading: {why}");
    let _ = WAITED.set((Kind::Held, why));
    ExitCode::SUCCESS
}

/// Whether an automatic upgrade in `mode`, whose changes take effect at `tier`, switches now
/// rather than at the next boot.
pub fn switches_now(mode: Mode, tier: Option<Tier>) -> bool {
    match mode {
        Mode::Now => true,
        Mode::Boot => false,
        Mode::Auto => tier.is_none_or(|tier| tier <= Tier::NextLogin),
    }
}

/// How the last automatic upgrade went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// When, as `2026-11-16 03:12:09` in UTC.
    pub at: String,
    pub kind: Kind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Done,
    /// Not upgraded yet: it would build, which `updates.build = false` leaves to a cache, or a
    /// module's guard says it's too early.
    Waiting,
    /// Not upgraded: it would trust a cache or key, or didn't boot before, and someone applies it
    /// by hand.
    Held,
    Failed,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Waiting => "waiting",
            Self::Held => "held",
            Self::Failed => "failed",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::Done, Self::Waiting, Self::Held, Self::Failed]
            .into_iter()
            .find(|kind| kind.name() == name)
    }
}

impl Outcome {
    pub fn to_json(&self) -> serde_json::Value {
        json!({ "at": self.at, "kind": self.kind.name(), "message": self.message })
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            Kind::Done => write!(
                f,
                "the last automatic upgrade, {}: {}",
                self.at, self.message
            ),
            Kind::Waiting => write!(
                f,
                "the last automatic upgrade waited, {}: {}",
                self.at, self.message
            ),
            Kind::Held => write!(
                f,
                "the last automatic upgrade is held, {}: {}",
                self.at, self.message
            ),
            Kind::Failed => write!(
                f,
                "the last automatic upgrade failed, {}: {}",
                self.at, self.message
            ),
        }
    }
}

/// Keeps `kind` with `message` as the outcome of the automatic upgrade that ran now.
pub fn keep(root: &Path, kind: Kind, message: &str) -> Result<(), String> {
    let path = root.join(OUTCOME);
    let outcome = Outcome {
        at: crate::switching::now_utc(),
        kind,
        message: message.to_owned(),
    };
    let text = outcome.to_json().to_string();
    whole::write(&path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))?;
    write_notice(root, Some(&outcome))
}

/// Clears what logins show once the machine at `root` switched by hand to a system whose
/// configuration came from `from`, when that's `follows`: the machine is up to date with it,
/// whatever upgrading on its own did before.
pub fn applied_by_hand(
    root: &Path,
    follows: &str,
    from: Option<&ConfigFrom>,
) -> Result<(), String> {
    if from.is_some_and(|from| from.is(follows)) {
        write_notice(root, None)
    } else {
        Ok(())
    }
}

fn write_notice(root: &Path, outcome: Option<&Outcome>) -> Result<(), String> {
    let needs_someone = outcome.filter(|outcome| matches!(outcome.kind, Kind::Failed | Kind::Held));
    crate::notice::set(
        root,
        NOTICE,
        needs_someone.map(Outcome::to_string).as_deref(),
    )
}

/// How the last automatic upgrade on the machine at `root` went, when one ran.
pub fn last(root: &Path) -> Option<Outcome> {
    let text = std::fs::read_to_string(root.join(OUTCOME)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(Outcome {
        at: value["at"].as_str()?.to_owned(),
        kind: Kind::from_name(value["kind"].as_str()?)?,
        message: value["message"].as_str()?.to_owned(),
    })
}

/// Keeps how an automatic upgrade from `follows` went, as `result` says, and passes it on.
pub fn finish(
    root: &Path,
    follows: &str,
    result: Result<ExitCode, String>,
) -> Result<ExitCode, String> {
    let (kind, message) = match &result {
        Ok(_) if let Some((kind, why)) = WAITED.get() => (*kind, why.clone()),
        Ok(code) if *code != ExitCode::SUCCESS => (
            Kind::Failed,
            "it stopped with errors; `journalctl -u wrath-upgrade` has them".to_owned(),
        ),
        Ok(_) => {
            crate::release::follow::accepted()?;
            let message = match (
                crate::release::follow::done_message(),
                crate::config_from::get(),
            ) {
                (Some(release), _) => release,
                (None, Some(from)) => format!("up to date with {from}"),
                (None, None) => format!("up to date with {follows}"),
            };
            (Kind::Done, message)
        }
        Err(message) => (Kind::Failed, message.clone()),
    };
    keep(root, kind, &message)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_waits_for_a_boot_only_for_changes_that_need_one() {
        for (tier, now) in [
            (None, true),
            (Some(Tier::Live), true),
            (Some(Tier::NextLogin), true),
            (Some(Tier::SoftReboot), false),
            (Some(Tier::Reboot), false),
        ] {
            assert_eq!(switches_now(Mode::Auto, tier), now, "{tier:?}");
        }
        assert!(switches_now(Mode::Now, Some(Tier::Reboot)));
        assert!(!switches_now(Mode::Boot, Some(Tier::Live)));
    }

    #[test]
    fn logins_show_a_failure_until_upgrades_work_or_what_is_followed_is_applied_by_hand() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wrath/system")).unwrap();
        let notice = || crate::notice::get(root.path(), NOTICE);
        let follows = "github:johnae/machines//framework";
        let there = ConfigFrom::Url {
            url: follows.into(),
            rev: None,
            date: None,
            release: None,
        };
        let checkout = ConfigFrom::Dir("/home/john/machines/framework".into());

        keep(root.path(), Kind::Failed, "no network").unwrap();
        let failed = notice().unwrap();
        assert!(
            failed.starts_with("wrath: the last automatic upgrade failed"),
            "{failed}"
        );
        assert!(failed.contains("no network"), "{failed}");
        keep(root.path(), Kind::Done, "up to date").unwrap();
        assert_eq!(notice(), None);

        // Applied by hand from somewhere else, the failure stays; from what it follows, it's up
        // to date, so there's nothing to say.
        keep(root.path(), Kind::Failed, "no network").unwrap();
        applied_by_hand(root.path(), follows, Some(&checkout)).unwrap();
        assert!(notice().unwrap().contains("no network"));
        applied_by_hand(root.path(), follows, Some(&there)).unwrap();
        assert_eq!(notice(), None);
        applied_by_hand(root.path(), follows, Some(&there)).unwrap();
        assert_eq!(notice(), None);
    }

    #[test]
    fn waiting_for_a_cache_is_kept_for_status_and_logins_say_nothing_of_it() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wrath/system")).unwrap();
        keep(root.path(), Kind::Failed, "no network").unwrap();
        keep(root.path(), Kind::Waiting, "it would build 1 (jq)").unwrap();
        assert_eq!(crate::notice::get(root.path(), NOTICE), None);
        let last = last(root.path()).unwrap();
        assert_eq!(last.kind, Kind::Waiting);
        assert!(
            last.to_string()
                .starts_with("the last automatic upgrade waited, ")
        );
    }

    #[test]
    fn a_new_cache_or_key_holds_an_upgrade_and_logins_say_so() {
        let cache = |url: &str, keys: &[&str]| wrath_model::Cache {
            url: url.to_owned(),
            keys: keys.iter().map(|key| (*key).to_owned()).collect(),
        };
        let with = |caches: &[(&str, wrath_model::Cache)]| Model {
            caches: caches
                .iter()
                .map(|(name, cache)| ((*name).to_owned(), cache.clone()))
                .collect(),
            ..Model::default()
        };
        let one = with(&[("wrath", cache("https://c", &["wrath-1:aa"]))]);
        assert_eq!(
            new_trust(&Model::default(), &one),
            ["cache wrath (https://c)", "key wrath-1:aa for wrath"]
        );
        assert!(new_trust(&one, &one).is_empty());
        // Trusting less is no reason to wait.
        assert!(new_trust(&one, &with(&[("wrath", cache("https://c", &[]))])).is_empty());
        let rekeyed = with(&[("wrath", cache("https://c", &["wrath-1:aa", "wrath-2:bb"]))]);
        assert_eq!(new_trust(&one, &rekeyed), ["key wrath-2:bb for wrath"]);
        let moved = with(&[("wrath", cache("https://d", &["wrath-1:aa"]))]);
        assert_eq!(new_trust(&one, &moved), ["cache wrath (https://d)"]);

        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wrath/system")).unwrap();
        keep(
            root.path(),
            Kind::Held,
            "it would trust key wrath-2:bb for wrath",
        )
        .unwrap();
        let notice = crate::notice::get(root.path(), NOTICE).unwrap();
        assert!(
            notice.contains("the last automatic upgrade is held, "),
            "{notice}"
        );
        assert_eq!(last(root.path()).unwrap().kind, Kind::Held);
    }

    #[test]
    fn automatic_upgrades_build_unless_the_configuration_says_not_to() {
        let mut model = Model::default();
        assert!(builds(&model));
        model
            .options
            .insert("updates.build".into(), wrath_eval::Value::Bool(false));
        assert!(!builds(&model));
        model
            .options
            .insert("updates.build".into(), wrath_eval::Value::Bool(true));
        assert!(builds(&model));
    }
}
