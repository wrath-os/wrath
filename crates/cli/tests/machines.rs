//! `wrath machines` as a program runs it, with a starmole that knows two machines and reaches
//! neither.

#![allow(clippy::disallowed_methods, reason = "tests lose no power")]

use std::process::{Command, Output};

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
    let dir = tempfile::tempdir().unwrap();
    let starmole = dir.path().join("starmole");
    std::fs::write(&starmole, STARMOLE).unwrap();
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
