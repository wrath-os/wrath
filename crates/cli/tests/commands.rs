//! Commands modules add: what evaluation refuses, pointing at the module.

#![allow(clippy::disallowed_methods, reason = "tests lose no power")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn grapes() -> PathBuf {
    std::env::var_os("WRATH_GRAPES").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../grapes"),
        PathBuf::from,
    )
}

/// What `wrath check` says of `fixtures/configs/basic` with grapes' modules and one more, which
/// adds a command named `name` that uses `uses`.
fn checked_with_command(name: &str, uses: &str) -> String {
    checked_with(&format!(
        "ctx.command(\"{name}\", run = \"extra/run.sh\", uses = [\"{uses}\"], doc = \"Runs.\")"
    ))
}

/// As [`checked_with_command`], with a module that renders `body`.
fn checked_with(body: &str) -> String {
    let modules = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(grapes().join("modules")).unwrap() {
        let entry = entry.unwrap();
        std::os::unix::fs::symlink(entry.path(), modules.path().join(entry.file_name())).unwrap();
    }
    std::fs::create_dir(modules.path().join("extra")).unwrap();
    std::fs::write(modules.path().join("extra/run.sh"), "#!/bin/sh\n").unwrap();
    let module = format!(
        "def render(ctx: Context):\n    {body}\n\n\
         module(name = \"extra\", options = {{}}, render = render)\n"
    );
    std::fs::write(modules.path().join("zz-extra.star"), module).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_wrath"))
        .args([
            "--offline",
            "check",
            "-C",
            "fixtures/configs/basic",
            "--modules",
        ])
        .arg(modules.path())
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .env("WRATH_GRAPES", grapes())
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_command_cant_take_a_built_in_name_or_use_a_package_there_is_none_of() {
    let said = checked_with_command("plan things", "coreutils");
    assert!(
        said.contains("command `plan things`: `wrath plan` is one of wrath's own commands")
            && said.contains("zz-extra.star:2:5"),
        "{said}"
    );
    let said = checked_with_command("extra run", "coreutilz");
    assert!(
        said.contains("command `extra run` uses `coreutilz`, and there's no such package")
            && said.contains("did you mean `coreutils`?"),
        "{said}"
    );
    let said = checked_with_command("extra run", "coreutils");
    assert!(!said.contains("error"), "{said}");
}

#[test]
fn a_guard_runs_commands_its_module_adds() {
    let said = checked_with("ctx.guard([\"a.service\"], before = \"extra wait\")");
    assert!(
        said.contains("the guard runs `wrath extra wait`, which the module doesn't add")
            && said.contains("zz-extra.star:2:5"),
        "{said}"
    );
}
