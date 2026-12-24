//! Whether a release is good on a machine whose configuration has `updates.soak`: it has run that
//! long with everything well each time the upgrade timer looked. What the machine found is a status
//! as [`crate::kinds`] reads them, so the agent gives it out as `get:release` and `status` shows it.
//! It's kept over reboots, unlike those.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use wrath_build::whole;

/// Where the machine keeps what it found.
pub(crate) const ANSWERS: &str = "wrath/system/soak.json";

/// How many answers are kept, the newest last.
const MOST_ANSWERS: usize = 50;

/// The command that says whether the running system is well, which the `updates` module adds.
const HEALTH: &str = "updates health";

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Answers {
    /// The last thing found, for people.
    message: String,
    /// Whether that's something wrong. It isn't called `healthy`, which the machine's own health
    /// goes by, as this goes by that.
    #[serde(default)]
    wrong: bool,
    releases: Vec<Answer>,
    /// The release on its way to being good.
    soaking: Option<Soaking>,
}

/// What a machine found of one release.
pub(crate) enum Found {
    Good,
    /// Never ran it for long enough, but called a later one good.
    Later,
    /// Failed, or not good yet, said as what the machine does.
    Not(String),
}

/// What became of a release here.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Answer {
    serial: u64,
    hash: String,
    good: bool,
    /// When, in seconds since 1970.
    at: i64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Soaking {
    hash: String,
    /// The boot it runs in. Another one starts the time over, so time spent off doesn't count.
    boot: String,
    /// Since when, in seconds of that boot, which no clock that's set changes.
    since: u64,
    /// How many seconds were left when it was last looked at.
    left: u64,
}

/// A release a machine took: its serial and its record's hash.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Taken<'a> {
    pub serial: u64,
    pub hash: &'a str,
}

/// How the machine gets on with the release it took last.
#[derive(Debug)]
pub(crate) enum State {
    /// It runs, with everything well.
    Well,
    /// It runs, and this is wrong.
    Unwell(String),
    /// It didn't boot, so another system runs.
    NotBooted,
    /// Another system runs, such as while this one waits for the next boot.
    Elsewhere,
}

/// When it's looked at.
struct Moment {
    boot: String,
    /// Seconds awake since that boot.
    up: u64,
    /// Seconds since 1970.
    now: i64,
}

impl Moment {
    fn here() -> Result<Self, String> {
        let boot = "/proc/sys/kernel/random/boot_id";
        let id = fs::read_to_string(boot).map_err(|e| format!("{boot}: {e}"))?;
        let up = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        Ok(Self {
            boot: id.trim().to_owned(),
            up: up.tv_sec.cast_unsigned(),
            now: super::follow::now(),
        })
    }
}

/// How long the release the machine at `root` runs has left before it's good, when it's soaking.
pub(crate) fn left(root: &Path) -> Option<String> {
    let answers = Answers::read(root);
    answers.soaking.is_some().then_some(answers.message)
}

impl Answers {
    /// What the machine at `root` found so far. One that can't be read starts over, which only
    /// makes others wait longer.
    fn read(root: &Path) -> Self {
        let text = fs::read(root.join(ANSWERS)).unwrap_or_default();
        serde_json::from_slice(&text).unwrap_or_default()
    }

    fn write(&self, root: &Path) -> Result<(), String> {
        let path = root.join(ANSWERS);
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        whole::write(&path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))
    }

    fn found(&self, hash: &str) -> Option<bool> {
        let answer = self.releases.iter().find(|answer| answer.hash == hash);
        answer.map(|answer| answer.good)
    }

    /// What the machine whose answers these are found of release `serial`, whose record is `hash`.
    /// None when it has run no release, as far as it knows.
    pub(crate) fn on(&self, serial: u64, hash: &str) -> Option<Found> {
        let soaking = self.soaking.as_ref().filter(|s| s.hash == hash);
        let later = || self.releases.iter().any(|a| a.good && a.serial > serial);
        let why = match (self.found(hash), soaking) {
            (Some(true), _) => return Some(Found::Good),
            (_, Some(soaking)) => format!("has {} left", minutes(soaking.left)),
            (Some(false), None) => "failed it".to_owned(),
            (None, None) if later() => return Some(Found::Later),
            (None, None) if self.message.is_empty() => return None,
            (None, None) => format!("says {}", self.message),
        };
        Some(Found::Not(why))
    }

    /// When release `serial`, whose record is `hash`, or else the first later one, was called good
    /// here.
    pub(crate) fn good_since(&self, serial: u64, hash: &str) -> Option<i64> {
        let good = || self.releases.iter().filter(|answer| answer.good);
        let this = good().find(|answer| answer.hash == hash);
        this.map(|answer| answer.at).or_else(|| {
            let later = good().filter(|answer| answer.serial > serial);
            later.map(|answer| answer.at).min()
        })
    }

    fn answer(&mut self, taken: Taken, good: bool, now: i64) {
        self.releases.retain(|answer| answer.hash != taken.hash);
        self.releases.push(Answer {
            serial: taken.serial,
            hash: taken.hash.to_owned(),
            good,
            at: now,
        });
        let extra = self.releases.len().saturating_sub(MOST_ANSWERS);
        self.releases.drain(..extra);
        self.soaking = None;
    }

    /// Notes that `taken` is in `state` at `at`. Gives why the machine should stay on it, when it's
    /// well and hasn't run for `soak` seconds yet. One that isn't well is better left for a newer
    /// one.
    fn look(&mut self, taken: Taken, state: State, soak: u64, at: &Moment) -> Option<String> {
        let serial = taken.serial;
        let known = self.found(taken.hash);
        if known == Some(true) {
            return None;
        }
        let before = self.soaking.take();
        self.wrong = matches!(state, State::Unwell(_) | State::NotBooted);
        match state {
            State::Well => {}
            State::Unwell(why) => {
                self.message = format!("release {serial} isn't good here yet: {why}");
                return None;
            }
            State::NotBooted => {
                self.message = format!("release {serial} didn't boot here");
                if known.is_none() {
                    self.answer(taken, false, at.now);
                }
                return None;
            }
            State::Elsewhere => {
                self.message = format!("release {serial} isn't what runs here");
                return None;
            }
        }
        let since = before
            .filter(|s| s.hash == taken.hash && s.boot == at.boot && s.since <= at.up)
            .map_or(at.up, |s| s.since);
        let left = soak.saturating_sub(at.up - since);
        if left == 0 {
            self.answer(taken, true, at.now);
            self.message = format!("release {serial} is good here");
            return None;
        }
        self.soaking = Some(Soaking {
            hash: taken.hash.to_owned(),
            boot: at.boot.clone(),
            since,
            left,
        });
        let left = minutes(left);
        self.message = format!("release {serial} has {left} left before it's good here");
        Some(self.message.clone())
    }
}

/// `seconds` as people say them, to the minute.
pub(super) fn minutes(seconds: u64) -> String {
    crate::generations::duration(seconds.div_ceil(60) * 60)
}

/// Notes how the machine at `root` gets on with the release it took last, and gives why it should
/// stay on it for now, when it should.
pub(crate) fn look(
    root: &Path,
    taken: Taken,
    state: State,
    soak: u64,
) -> Result<Option<String>, String> {
    let mut answers = Answers::read(root);
    let stays = answers.look(taken, state, soak, &Moment::here()?);
    answers.write(root)?;
    Ok(stays)
}

/// Notes that switching to a release failed on the machine at `root`.
pub(crate) fn failed(root: &Path, taken: Taken) -> Result<(), String> {
    let mut answers = Answers::read(root);
    answers.answer(taken, false, super::follow::now());
    answers.message = format!("switching to release {} failed here", taken.serial);
    answers.wrong = true;
    answers.write(root)
}

/// Forgets what a machine at `root` that no longer goes first found.
pub(crate) fn forget(root: &Path) -> Result<(), String> {
    let path = root.join(ANSWERS);
    crate::notice::remove(&path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Starts the time over on the machine at `root`, which couldn't look at how it's doing.
pub(crate) fn missed(root: &Path) -> Result<(), String> {
    let mut answers = Answers::read(root);
    if answers.soaking.take().is_none() {
        return Ok(());
    }
    answers.message = "the releases couldn't be read, so the time starts over".to_owned();
    answers.write(root)
}

/// Whether the running system is well, as its own command and its services say.
pub(crate) fn health() -> State {
    let (code, said) = crate::guard::run(Path::new("/run/system"), HEALTH, &[]);
    if code != Some(0) {
        return State::Unwell(if said.is_empty() {
            format!("`wrath {HEALTH}` failed")
        } else {
            said
        });
    }
    unhealthy(Path::new("/")).map_or(State::Well, State::Unwell)
}

/// The first service of the machine at `root` that says it isn't healthy, and why.
fn unhealthy(root: &Path) -> Option<String> {
    let said = crate::kinds::said(root);
    let (kind, status) = said.iter().find(|(_, status)| status["healthy"] == false)?;
    let why = status["message"].as_str().filter(|why| !why.is_empty());
    Some(format!("{kind}: {}", why.unwrap_or("not healthy")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: Taken = Taken {
        serial: 1,
        hash: "sha256-1",
    };
    const TWO: Taken = Taken {
        serial: 2,
        hash: "sha256-2",
    };

    fn at(boot: &str, up: u64) -> Moment {
        Moment {
            boot: boot.to_owned(),
            up,
            now: 1000,
        }
    }

    #[test]
    fn a_release_is_good_once_it_ran_well_for_long_enough() {
        let mut answers = Answers::default();
        let stays = answers.look(ONE, State::Well, 7200, &at("a", 100));
        let left = "release 1 has 2 hours left before it's good here";
        assert_eq!(stays.as_deref(), Some(left));
        let stays = answers.look(ONE, State::Well, 7200, &at("a", 100 + 4830));
        let left = "release 1 has 40 minutes left before it's good here";
        assert_eq!(stays.as_deref(), Some(left));
        assert_eq!(answers.soaking.as_ref().unwrap().left, 2370);
        assert_eq!(answers.found(ONE.hash), None);

        assert_eq!(answers.look(ONE, State::Well, 7200, &at("a", 7300)), None);
        assert_eq!(answers.found(ONE.hash), Some(true));
        assert_eq!(answers.message, "release 1 is good here");
        // It stays good, whatever comes after.
        let unwell = State::Unwell("late".to_owned());
        assert_eq!(answers.look(ONE, unwell, 7200, &at("b", 5)), None);
        assert_eq!(answers.found(ONE.hash), Some(true));
        // The next one starts from nothing.
        assert!(answers.look(TWO, State::Well, 60, &at("a", 9000)).is_some());
        assert_eq!(answers.look(TWO, State::Well, 60, &at("a", 9060)), None);
        assert_eq!(answers.releases.len(), 2);
    }

    #[test]
    fn whatever_goes_wrong_starts_the_time_over_and_holds_nothing_back() {
        let mut answers = Answers::default();
        assert!(answers.look(ONE, State::Well, 100, &at("a", 0)).is_some());
        let unwell = State::Unwell("nginx.service failed".to_owned());
        assert_eq!(answers.look(ONE, unwell, 100, &at("a", 90)), None);
        let why = "release 1 isn't good here yet: nginx.service failed";
        assert_eq!(answers.message, why);
        assert!(answers.look(ONE, State::Well, 100, &at("a", 110)).is_some());
        assert!(answers.look(ONE, State::Well, 100, &at("a", 200)).is_some());
        assert_eq!(
            answers.look(ONE, State::Elsewhere, 100, &at("a", 205)),
            None
        );
        assert!(answers.look(ONE, State::Well, 100, &at("a", 215)).is_some());
        // A boot does too, also one that has been up for longer.
        assert!(answers.look(ONE, State::Well, 100, &at("b", 900)).is_some());
        assert!(answers.look(ONE, State::Well, 100, &at("b", 999)).is_some());
        assert_eq!(answers.look(ONE, State::Well, 100, &at("b", 1000)), None);
        assert_eq!(answers.found(ONE.hash), Some(true));
    }

    #[test]
    fn one_that_didnt_boot_failed_until_it_runs_well() {
        let mut answers = Answers::default();
        assert_eq!(answers.look(ONE, State::NotBooted, 10, &at("a", 0)), None);
        assert_eq!(answers.found(ONE.hash), Some(false));
        assert_eq!(answers.message, "release 1 didn't boot here");
        assert!(answers.look(ONE, State::Well, 10, &at("b", 0)).is_some());
        assert_eq!(answers.found(ONE.hash), Some(false));
        assert_eq!(answers.look(ONE, State::Well, 10, &at("b", 10)), None);
        assert_eq!(answers.found(ONE.hash), Some(true));
        assert_eq!(answers.releases.len(), 1);
        // One that failed before and then falls back again isn't on its way to anything.
        let mut answers = Answers::default();
        answers.look(ONE, State::NotBooted, 10, &at("a", 0));
        answers.look(ONE, State::Well, 10, &at("b", 0));
        answers.look(ONE, State::NotBooted, 10, &at("c", 0));
        assert_eq!(answers.soaking, None);
    }

    #[test]
    fn answers_are_kept_as_a_status_the_newest_fifty() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("wrath/system")).unwrap();
        forget(root.path()).unwrap();
        for serial in 1..=60 {
            let hash = format!("sha256-{serial}");
            let taken = Taken {
                serial,
                hash: &hash,
            };
            failed(root.path(), taken).unwrap();
        }
        let status = &crate::kinds::said(root.path())["release"];
        assert_eq!(status["message"], "switching to release 60 failed here");
        let releases = status["releases"].as_array().unwrap();
        assert_eq!(releases.len(), MOST_ANSWERS);
        assert_eq!(releases[0]["serial"], 11);
        forget(root.path()).unwrap();
        assert!(crate::kinds::said(root.path()).is_empty());
    }

    #[test]
    fn a_look_that_was_missed_starts_the_time_over() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("wrath/system")).unwrap();
        missed(root.path()).unwrap();
        assert!(!root.path().join(ANSWERS).exists());
        assert!(look(root.path(), ONE, State::Well, 100).unwrap().is_some());
        missed(root.path()).unwrap();
        assert_eq!(Answers::read(root.path()).soaking, None);
    }

    #[test]
    fn a_service_that_says_it_isnt_healthy_counts() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("run/wrath/status/backups");
        fs::create_dir_all(&dir).unwrap();
        let said = |status: &str| {
            fs::write(dir.join("status.json"), status).unwrap();
            unhealthy(root.path())
        };
        assert_eq!(said(r#"{"healthy": true}"#), None);
        assert_eq!(
            said(r#"{"healthy": null, "message": "in no cluster"}"#),
            None
        );
        let why = said(r#"{"healthy": false, "message": "the last one failed"}"#);
        assert_eq!(why.as_deref(), Some("backups: the last one failed"));
        let why = said(r#"{"healthy": false, "message": ""}"#);
        assert_eq!(why.as_deref(), Some("backups: not healthy"));
    }
}
