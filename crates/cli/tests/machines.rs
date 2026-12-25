//! `wrath machines` as a program runs it, with a starmole that knows two machines and reaches
//! neither.

#![allow(clippy::disallowed_methods, reason = "tests lose no power")]

use std::process::{Command, Output};
use std::time::{Duration, Instant};

const STARMOLE: &str = r#"
case $1 in
status)
    echo '{"peers": [{"name": "n1", "tags": ["gpu"], "path": null, "last_seen": null},
        {"name": "pending-1", "path": null, "last_seen": null}]}' ;;
*)
    echo "no path to $2" >&2
    exit 1 ;;
esac
"#;

fn machines(args: &[&str]) -> Output {
    machines_of(STARMOLE, args)
}

fn machines_of(script: &str, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let starmole = dir.path().join("starmole");
    std::fs::write(&starmole, script).unwrap();
    Command::new(env!("CARGO_BIN_EXE_wrath"))
        .arg("machines")
        .args(args)
        .env("WRATH_STARMOLE", format!("sh {}", starmole.display()))
        .env("WRATH_SSH", "none")
        .output()
        .unwrap()
}

#[test]
fn every_machine_starmole_knows_has_a_line_and_data() {
    let said = machines(&[]);
    let printed = String::from_utf8_lossy(&said.stdout).into_owned();
    assert_eq!(printed, "n1  silent, never seen\n", "{said:?}");

    let said = machines(&["--json"]);
    assert!(said.status.success(), "{said:?}");
    let data: serde_json::Value = serde_json::from_slice(&said.stdout).unwrap();
    assert_eq!(data["machines"][0]["name"], "n1");
    assert_eq!(data["machines"][0]["how"], "silent");
    assert_eq!(data["machines"][0]["tags"], serde_json::json!(["gpu"]));
    assert_eq!(data["machines"].as_array().map(Vec::len), Some(1));
    assert_eq!(data["clusters"], serde_json::json!([]));
}

#[test]
fn pending_machines_that_are_gone_are_waited_for_together() {
    let script = r#"
case $1 in
status)
    echo '{"peers": [{"name": "pending-1"}, {"name": "pending-2"}, {"name": "pending-3"},
        {"name": "pending-4"}, {"name": "pending-5"}, {"name": "pending-6"}]}' ;;
*)
    sleep 2
    echo "no path to $2" >&2
    exit 1 ;;
esac
"#;
    let started = Instant::now();
    let said = machines_of(script, &["pending"]);
    let took = started.elapsed();
    let printed = String::from_utf8_lossy(&said.stdout).into_owned();
    let names: Vec<_> = printed.lines().map(|line| &line[..9]).collect();
    let all = [1, 2, 3, 4, 5, 6].map(|n| format!("pending-{n}"));
    assert_eq!(names, all, "{said:?}");
    assert_eq!(printed.matches("no path to pending-").count(), 6);
    assert!(took < Duration::from_secs(10), "{took:?}");
}
