//! Waiting for the machines `updates.after` names to call a release good, which those with
//! `updates.soak` do. They're asked over starmole, by the agent's `get:release`. With
//! `updates.over`, each machine that waited takes it at a place of its own in that time.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::soak::{Answers, Found, minutes};

/// How long all of them together get to answer.
const PATIENCE: Duration = Duration::from_secs(30);

/// What a machine answered, or why it didn't.
pub(crate) type Answer = (String, Result<Answers, String>);

/// Asks the machines `names`, all at once.
pub(crate) fn ask(names: &[String]) -> Vec<Answer> {
    let asked: Vec<_> = names
        .iter()
        .map(|name| {
            let (send, said) = mpsc::channel();
            let asks = name.clone();
            // One that's stuck is left behind, and ends with this command.
            std::thread::spawn(move || send.send(answer(&asks)));
            (name.clone(), said)
        })
        .collect();
    let ends = Instant::now() + PATIENCE;
    asked
        .into_iter()
        .map(|(name, said)| {
            let left = ends.saturating_duration_since(Instant::now());
            let late = |_| Err("it took too long".to_owned());
            (name, said.recv_timeout(left).unwrap_or_else(late))
        })
        .collect()
}

fn answer(name: &str) -> Result<Answers, String> {
    let said = crate::host::Remote::through_starmole(name)?.kind("release")?;
    if said.is_null() {
        return Ok(Answers::default());
    }
    serde_json::from_value(said).map_err(|e| format!("its answer can't be read: {e}"))
}

/// Why release `serial`, whose record hashes to `hash`, has to wait, by what the machines asked
/// said: some machine called it good, more than half called it or a later one good, and none that
/// answers says otherwise. A later one counts since machines that look at different times skip
/// different releases, and might never all run the same one.
pub(crate) fn waits(answers: &[Answer], serial: u64, hash: &str) -> Option<String> {
    let mut good = Vec::new();
    let mut later = Vec::new();
    let mut said = Vec::new();
    let mut silent = Vec::new();
    for (name, answer) in answers {
        match answer.as_ref().map(|answers| answers.on(serial, hash)) {
            Ok(Some(Found::Good)) => good.push(name.as_str()),
            Ok(Some(Found::Later)) => later.push(name.as_str()),
            Ok(Some(Found::Not(why))) => said.push(format!("{name} {why}")),
            Ok(None) => silent.push(format!("{name} has run no release yet")),
            Err(why) => silent.push(format!("{name} doesn't answer ({why})")),
        }
    }
    if said.is_empty() && !good.is_empty() && (good.len() + later.len()) * 2 > answers.len() {
        return None;
    }
    if !later.is_empty() {
        said.insert(0, format!("{} went past it", later.join(", ")));
    }
    if !good.is_empty() {
        said.insert(0, format!("it's good on {}", good.join(", ")));
    }
    said.extend(silent);
    Some(format!("waits: {}", crate::kinds::short(&said.join("; "))))
}

/// Why the machine `name` has to wait a while longer for release `serial`, which nothing in
/// `answers` holds back: the machines that waited each have a place in the `over` seconds from when
/// the last of those asked called it good.
pub(crate) fn later(
    answers: &[Answer],
    (serial, hash): (u64, &str),
    (name, over): (&str, u64),
    now: i64,
) -> Option<String> {
    let good = answers
        .iter()
        .filter_map(|(_, answer)| answer.as_ref().ok()?.good_since(serial, hash))
        .max()?;
    let goes = good.saturating_add_unsigned(place(name, serial, over));
    let left = u64::try_from(goes.saturating_sub(now))
        .ok()
        .filter(|left| *left > 0)?;
    Some(format!(
        "waits: it's good on the machines that go first, and this one takes it in {}",
        minutes(left)
    ))
}

/// Where in `over` seconds the machine `name` takes release `serial`: anywhere, but always the
/// same, and another place for each release, so it isn't the same machines that go early.
fn place(name: &str, serial: u64, over: u64) -> u64 {
    let digest = Sha256::digest(format!("{serial} {name}"));
    let start = digest
        .first_chunk()
        .map_or(0, |bytes| u64::from_be_bytes(*bytes));
    start % over.max(1)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const HASH: &str = "sha256-2";

    fn said(name: &str, status: Value) -> Answer {
        (name.to_owned(), Ok(serde_json::from_value(status).unwrap()))
    }

    fn good(name: &str) -> Answer {
        let releases = json!([
            { "serial": 1, "hash": "sha256-1", "good": false, "at": 1 },
            { "serial": 2, "hash": HASH, "good": true, "at": 1 },
        ]);
        said(
            name,
            json!({ "message": "release 2 is good here", "releases": releases }),
        )
    }

    fn silent(name: &str) -> Answer {
        (name.to_owned(), Err("no route".to_owned()))
    }

    #[test]
    fn a_release_is_taken_once_everyone_who_answers_calls_it_good_and_most_do() {
        assert_eq!(waits(&[good("a")], 2, HASH), None);
        assert_eq!(waits(&[good("a"), good("b"), silent("c")], 2, HASH), None);
        let half = waits(&[good("a"), silent("b")], 2, HASH).unwrap();
        assert_eq!(half, "waits: it's good on a; b doesn't answer (no route)");
        assert!(waits(&[silent("a")], 2, HASH).is_some());
        // Good is about this release, whatever became of others.
        assert!(waits(&[good("a")], 1, "sha256-1").is_some());
        assert!(waits(&[good("a")], 3, "sha256-3").is_some());
    }

    #[test]
    fn machines_that_never_run_the_same_release_dont_hold_it_up() {
        let ran = |name: &str, serials: &[u64]| {
            let releases: Vec<_> = serials
                .iter()
                .map(|n| {
                    let hash = format!("sha256-{n}");
                    json!({ "serial": n, "hash": hash, "good": true, "at": 1 })
                })
                .collect();
            said(name, json!({ "message": "x", "releases": releases }))
        };
        let answers = [ran("a", &[1, 4]), ran("b", &[3])];
        assert_eq!(waits(&answers, 3, "sha256-3"), None);
        assert!(waits(&answers, 4, "sha256-4").is_some());
        // Somebody has to have run it.
        let why = "waits: a, b went past it";
        assert_eq!(waits(&answers, 2, HASH).as_deref(), Some(why));
        let failed = json!({ "message": "x", "releases": [
            { "serial": 3, "hash": "sha256-3", "good": false, "at": 1 },
            { "serial": 4, "hash": "sha256-4", "good": true, "at": 2 },
        ] });
        let answers = [ran("b", &[3]), said("c", failed)];
        assert!(waits(&answers, 3, "sha256-3").is_some());
    }

    #[test]
    fn machines_that_waited_take_it_spread_from_when_the_last_called_it_good() {
        let at = |name: &str, serial: u64, at: i64| {
            let hash = format!("sha256-{serial}");
            let releases = json!([{ "serial": serial, "hash": hash, "good": true, "at": at }]);
            said(name, json!({ "message": "x", "releases": releases }))
        };
        // The second went past it, which counts from when that one was good.
        let answers = [at("a", 2, 1000), at("b", 3, 5000), silent("c")];
        let place = i64::try_from(place("web-1", 2, 7200)).unwrap();
        let later = |now| later(&answers, (2, HASH), ("web-1", 7200), now);
        let why =
            "waits: it's good on the machines that go first, and this one takes it in 1 minute";
        assert_eq!(later(5000 + place - 1).as_deref(), Some(why));
        assert_eq!(later(5000 + place), None);
    }

    #[test]
    fn machines_go_at_places_of_their_own_that_differ_by_release() {
        let mut places: Vec<_> = (0..200)
            .map(|n| place(&format!("web-{n}"), 7, 1000))
            .collect();
        assert!(places.iter().all(|place| *place < 1000));
        assert_eq!(place("web-0", 7, 1000), places[0]);
        assert_ne!(place("web-0", 8, 1000), places[0]);
        places.sort_unstable();
        // Some go early and some late, with nothing like all of them at once.
        assert!(places[20] < 250 && places[180] > 750, "{places:?}");
    }

    #[test]
    fn one_that_failed_it_or_isnt_done_stops_it_and_says_so() {
        let left = json!({
            "message": "release 2 has 40 minutes left before it's good here",
            "releases": [],
            "soaking": { "hash": HASH, "boot": "x", "since": 0, "left": 2370 },
        });
        let answers = [good("a"), good("b"), said("c", left)];
        let why = "waits: it's good on a, b; c has 40 minutes left";
        assert_eq!(waits(&answers, 2, HASH).as_deref(), Some(why));

        let failed = json!({
            "message": "release 2 didn't boot here",
            "releases": [{ "serial": 2, "hash": HASH, "good": false, "at": 1 }],
        });
        let answers = [good("a"), good("b"), said("c", failed)];
        let why = "waits: it's good on a, b; c failed it";
        assert_eq!(waits(&answers, 2, HASH).as_deref(), Some(why));

        let unwell = json!({
            "message": "release 2 isn't good here yet: web.service failed", "releases": [],
        });
        let why = "waits: c says release 2 isn't good here yet: web.service failed";
        assert_eq!(waits(&[said("c", unwell)], 2, HASH).as_deref(), Some(why));
        let nothing = ("c".to_owned(), Ok(Answers::default()));
        let why = "waits: c has run no release yet";
        assert_eq!(waits(&[nothing], 2, HASH).as_deref(), Some(why));
    }
}
