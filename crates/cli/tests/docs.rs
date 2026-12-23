//! What the docs show from `examples/` is what's there, which a scenario runs.

#![allow(clippy::disallowed_methods, reason = "tests lose no power")]

use std::path::Path;

/// Each file of `examples/first-cluster` is in the tutorial, after a line with its name.
#[test]
fn the_first_cluster_tutorial_shows_the_files_its_scenario_runs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
    let page = read("docs/first-cluster.md");
    for name in [
        "common.toml",
        "roles/node.toml",
        "machines.toml",
        "installer/system.toml",
        "web.yaml",
    ] {
        let file = read(&format!("examples/first-cluster/{name}"));
        let shown = format!("\n# {name}\n{file}```\n");
        assert!(page.contains(&shown), "the tutorial has another {name}");
    }
}
