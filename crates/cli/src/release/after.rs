//! Waiting for the machines `updates.after` names to call a release good, which those with
//! `updates.soak` do. They're asked over starmole, by the agent's `get:release`.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::soak::{Answers, Found};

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
