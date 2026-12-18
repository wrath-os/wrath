//! Hardware profiles: what a machine is, named beside what it does, setting only hardware
//! options and saying which machines it fits.

use wrath_inventory::matching::Test;

use super::{eval_fs, eval_machine};
use crate::{MemFs, Value};

const HOST: &str = "[system]\nhostname = \"box\"\n";

const DESKTOP: (&str, &str) = (
    "hardware/framework-desktop.toml",
    "[matches]\nsystem.vendor = \"Framework\"\n\
     cpus = { vendor = \"amd\", cores = { at_least = 16 } }\n\
     memory.visible_bytes = { at_least = \"64G\" }\n\n\
     [hardware]\nfirmware = [\"amdgpu\"]\n\n[kernel]\nmodules = [\"amdgpu\"]\n",
);

fn names(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::List(items)) => items
            .iter()
            .map(|item| match item {
                Value::Str(text) => text.clone(),
                other => panic!("not a name: {other:?}"),
            })
            .collect(),
        other => panic!("not a list: {other:?}"),
    }
}

fn err(files: &[(&str, &str)], role: Option<&str>, hardware: Option<&str>) -> String {
    eval_machine(files, &[], role, hardware).expect_err("evaluation succeeded")
}

#[test]
fn a_machine_names_its_profile_and_gets_its_hardware_options_and_what_it_fits() {
    let files = [
        (
            "system.toml",
            "[machine]\nhardware = \"framework-desktop\"\n\n[system]\nhostname = \"box\"\n",
        ),
        DESKTOP,
    ];
    let evaluation = eval_machine(&files, &[], None, None).unwrap();

    assert_eq!(names(evaluation.get("kernel.modules")), ["amdgpu"]);
    assert_eq!(names(evaluation.get("hardware.firmware")), ["amdgpu"]);
    let hardware = evaluation.hardware().expect("a profile");
    assert_eq!(hardware.name, "framework-desktop");
    let tests: Vec<(String, &Test)> = hardware
        .matches
        .iter()
        .map(|condition| (condition.path.join("."), &condition.test))
        .collect();
    assert_eq!(tests.len(), 3);
    assert!(tests.contains(&("system.vendor".into(), &Test::IsName("Framework".into()))));
    assert!(tests.contains(&("memory.visible_bytes".into(), &Test::AtLeast(64 << 30))));
}

#[test]
fn a_machine_record_names_the_profile_of_a_machine_with_a_role() {
    let files = [
        ("roles/worker.toml", "[system]\nhostname = \"worker\"\n"),
        DESKTOP,
    ];
    let evaluation = eval_machine(&files, &[], Some("worker"), Some("framework-desktop")).unwrap();

    assert_eq!(names(evaluation.get("kernel.modules")), ["amdgpu"]);
    assert_eq!(
        evaluation.hardware().map(|h| h.name.as_str()),
        Some("framework-desktop")
    );
}

#[test]
fn without_a_profile_there_is_nothing_to_fit() {
    let evaluation = eval_machine(&[("system.toml", HOST)], &[], None, None).unwrap();

    assert_eq!(evaluation.hardware(), None);
}

#[test]
fn a_profile_includes_another() {
    let files = [
        (
            "system.toml",
            "[machine]\nhardware = \"desktop-gpu\"\n[system]\nhostname = \"box\"\n",
        ),
        (
            "hardware/desktop-gpu.toml",
            "include = [\"hardware/framework-desktop.toml\"]\n\
             [matches]\ngpus = { vendor = \"nvidia\", count = 1 }\n\
             [kernel]\nmodules = [\"nvidia\"]\n",
        ),
        DESKTOP,
    ];
    let evaluation = eval_machine(&files, &[], None, None).unwrap();

    assert_eq!(
        names(evaluation.get("kernel.modules")),
        ["amdgpu", "nvidia"]
    );
    let matched: Vec<String> = evaluation
        .hardware()
        .unwrap()
        .matches
        .iter()
        .map(|condition| condition.path.join("."))
        .collect();
    assert_eq!(
        matched,
        ["gpus", "cpus", "memory.visible_bytes", "system.vendor"]
    );
}

#[test]
fn a_profile_from_grapes() {
    let grapes = MemFs::new([DESKTOP]);
    let config = MemFs::new([(
        "system.toml",
        "[machine]\nhardware = \"grapes:framework-desktop\"\n[system]\nhostname = \"box\"\n",
    )])
    .with_source("grapes", grapes);
    let evaluation = eval_fs(&config).unwrap();

    assert_eq!(names(evaluation.get("kernel.modules")), ["amdgpu"]);
    assert_eq!(
        evaluation.hardware().map(|h| h.name.as_str()),
        Some("grapes:framework-desktop")
    );
}

#[test]
fn error_a_profile_sets_something_other_than_hardware() {
    let files = [
        ("system.toml", "[machine]\nhardware = \"box\"\n"),
        ("hardware/box.toml", "[system]\nhostname = \"box\"\n"),
    ];
    insta::assert_snapshot!(err(&files, None, None), @"
    error: a hardware profile only sets hardware options
     --> hardware/box.toml:1:2
      |
    1 | [system]
      |  ^^^^^^ not a hardware option
      = a profile sets `hardware`, `kernel`, `boot`, and says what it fits in `[matches]`
      = help: set it in the role, or in `system.toml`
    ");
}

#[test]
fn error_there_is_no_such_profile() {
    let files = [
        (
            "system.toml",
            "[machine]\nhardware = \"framework-laptop\"\n",
        ),
        DESKTOP,
    ];
    insta::assert_snapshot!(err(&files, None, None), @r#"
    error: there's no hardware profile `framework-laptop`
     --> system.toml:2:12
      |
    2 | hardware = "framework-laptop"
      |            ^^^^^^^^^^^^^^^^^^ named here
      = this configuration's profiles are `framework-desktop`
    "#);
}

#[test]
fn error_a_role_names_hardware() {
    let files = [
        (
            "roles/worker.toml",
            "[machine]\nhardware = \"framework-desktop\"\n",
        ),
        DESKTOP,
    ];
    insta::assert_snapshot!(err(&files, Some("worker"), None), @r#"
    error: a role doesn't say what hardware its machines are
     --> roles/worker.toml:2:12
      |
    2 | hardware = "framework-desktop"
      |            ^^^^^^^^^^^^^^^^^^^ named here
      = help: name each machine's in `machines.toml`, such as `w-01 = { role = "worker", hardware = "server" }`
    "#);
}

#[test]
fn error_a_profile_matches_what_changes_on_its_own_or_writes_it_wrong() {
    let files = [
        ("system.toml", "[machine]\nhardware = \"box\"\n"),
        (
            "hardware/box.toml",
            "[matches]\ndisks = { health = { passed = true } }\nsystem.vendr = \"Acme\"\n\
             memory.visible_bytes = { at_least = \"lots\" }\ncpus = { cores = \"many\" }\n",
        ),
    ];
    insta::assert_snapshot!(err(&files, None, None), @r#"
    error: `cpus.cores` is matched as a number, or `{ at_least = N }`
     --> hardware/box.toml:5:18
      |
    5 | cpus = { cores = "many" }
      |                  ^^^^^^ expected a number, or `{ at_least = N }`

    error: a profile can't match `disks.health`
     --> hardware/box.toml:2:11
      |
    2 | disks = { health = { passed = true } }
      |           ^^^^^^ here
      = it can match `kind`, `media`, `model`, `size_bytes`
      = only what says what the hardware is can be matched, and nothing that changes on its own, such as a disk's health

    error: `memory.visible_bytes` is matched as a size such as "80G", or `{ at_least = "80G" }`
     --> hardware/box.toml:4:24
      |
    4 | memory.visible_bytes = { at_least = "lots" }
      |                        ^^^^^^^^^^^^^^^^^^^^^ expected a size such as "80G", or `{ at_least = "80G" }`

    error: a profile can't match `system.vendr`
     --> hardware/box.toml:3:8
      |
    3 | system.vendr = "Acme"
      |        ^^^^^ here
      = help: did you mean `vendor`?
    "#);
}

#[test]
fn a_profile_includes_grapes_profiles_without_declaring_grapes() {
    let grapes = MemFs::new([(
        "hardware/amd-cpu.toml",
        "[matches]\ncpus = { vendor = \"amd\" }\n[kernel]\nmodules = [\"amd\"]\n",
    )]);
    let config = MemFs::new([
        (
            "system.toml",
            "[machine]\nhardware = \"box\"\n[system]\nhostname = \"box\"\n",
        ),
        (
            "hardware/box.toml",
            "include = [{ path = \"hardware/amd-cpu.toml\", source = \"grapes\" }]\n",
        ),
    ])
    .with_source("grapes", grapes);
    let evaluation = eval_fs(&config).unwrap();

    assert_eq!(names(evaluation.get("kernel.modules")), ["amd"]);
    assert_eq!(evaluation.hardware().unwrap().matches.len(), 1);
}
