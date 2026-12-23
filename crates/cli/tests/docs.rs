//! What the docs show from `examples/` is what's there, which a scenario runs.

#![allow(clippy::disallowed_methods, reason = "tests lose no power")]

use std::path::Path;

/// Each of `files` in `examples/NAME` is on the page `docs/NAME.md`, after a line with its name.
fn shows(name: &str, files: &[&str]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
    let page = read(&format!("docs/{name}.md"));
    for file in files {
        let text = read(&format!("examples/{name}/{file}"));
        let shown = format!("\n# {file}\n{text}```\n");
        assert!(page.contains(&shown), "docs/{name}.md has another {file}");
    }
}

#[test]
fn the_first_cluster_tutorial_shows_the_files_its_scenario_runs() {
    let files = [
        "common.toml",
        "roles/node.toml",
        "machines.toml",
        "installer/system.toml",
        "web.yaml",
    ];
    shows("first-cluster", &files);
}

#[test]
fn the_network_boot_tutorial_shows_the_files_its_scenario_runs() {
    let files = [
        "common.toml",
        "roles/node.toml",
        "installer/system.toml",
        "dnsmasq.conf",
    ];
    shows("netboot-cluster", &files);
}
