//! The shapes of the JSON wrath prints for other programs, held to `json-shapes.txt`, so a change
//! to one shows in review, and one that removes a field or changes what it means raises
//! `format`.

#![allow(clippy::disallowed_methods, reason = "tests lose no power")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn grapes() -> PathBuf {
    std::env::var_os("WRATH_GRAPES").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../grapes"),
        PathBuf::from,
    )
}

/// What `wrath args` printed, as JSON.
fn printed(args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_wrath"))
        .arg("--offline")
        .args(args)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .env("WRATH_GRAPES", grapes())
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "`wrath {}` printed no JSON: {e}\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Each field of `value` under `at`, with the kind of value it holds, or just its name where
/// it's null.
fn shape(value: &Value, at: &str, out: &mut BTreeSet<String>) {
    let kind = match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                shape(value, &format!("{at}.{key}"), out);
            }
            return;
        }
        Value::Array(items) => {
            out.insert(format!("{at}[]"));
            for item in items {
                shape(item, &format!("{at}[]"), out);
            }
            return;
        }
        Value::Null => {
            out.insert(at.to_owned());
            return;
        }
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
    };
    out.insert(format!("{at}: {kind}"));
}

#[test]
fn the_json_wrath_prints_changes_shape_only_with_its_format() {
    let modules = grapes().join("modules").display().to_string();
    let plan = printed(&[
        "plan",
        "--json",
        "--config",
        "fixtures/configs/basic-changed",
        "--against",
        "fixtures/configs/basic",
        "--modules",
        &modules,
    ]);
    let status = printed(&["status", "--json", "--config", "fixtures/configs/basic"]);
    assert_eq!(status["format"], plan["format"]);
    let mut shapes = BTreeSet::new();
    shape(&plan, "plan", &mut shapes);
    // What a machine says of itself depends on the machine, so only its fields are held.
    let Value::Object(fields) = &status else {
        panic!("status is an object: {status}")
    };
    shapes.extend(fields.keys().map(|key| format!("status.{key}")));
    let now: String = shapes.iter().map(|line| format!("{line}\n")).collect();

    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/json-shapes.txt");
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    let format = plan["format"].to_string();
    let recorded = text.lines().find_map(|line| line.strip_prefix("format = "));
    let listed: String = text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.starts_with("format = "))
        .map(|line| format!("{line}\n"))
        .collect();
    if std::env::var_os("WRATH_BLESS").is_some() {
        let header = "# The shape of what `plan --json` prints, and the fields of `status --json`. \
                      A test holds wrath to it:\n# a field that goes or changes meaning raises \
                      JSON_FORMAT, which `format` says.\n";
        std::fs::write(&file, format!("{header}format = {format}\n{now}")).unwrap();
        return;
    }
    assert_eq!(
        recorded,
        Some(format.as_str()),
        "the format changed; run this with WRATH_BLESS=1 to record it"
    );
    assert!(
        listed == now,
        "the JSON changed shape: added fields keep the format, and a field that goes or changes \
         meaning raises JSON_FORMAT; then run this with WRATH_BLESS=1.\nwas:\n{listed}\nis:\n{now}"
    );
}
