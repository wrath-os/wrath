//! What a machine detects about itself, and whether it has what a configuration requires.

use std::collections::BTreeMap;

use serde_json::Value;
use wrath_eval::{Requirement, Sources};
use wrath_inventory::Machine;

/// The facts requirements are about, by name: each with the values this machine has. A machine
/// can have several of some, such as GPUs, and none of a fact it can't detect. They come from
/// the inventory, read without running any program, since none of them needs one.
pub fn detect() -> BTreeMap<&'static str, Vec<String>> {
    let machine = Machine::at("/", Box::new(|_, _| Err("not needed".to_owned())));
    of(&wrath_inventory::read(&machine))
}

/// The facts in an inventory.
fn of(inventory: &Value) -> BTreeMap<&'static str, Vec<String>> {
    let mut gpus: Vec<String> = inventory["gpus"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|gpu| gpu["vendor"].as_str().map(str::to_owned))
        .collect();
    gpus.sort();
    gpus.dedup();
    // What the kernel sees, in whole GiB, rounded to the nearest. It's a little less than
    // what's installed, so a requirement of 64 can need `at_least = 62`.
    let memory_gb = inventory["memory"]["visible_bytes"]
        .as_u64()
        .map(|bytes| (bytes + (1 << 29)) >> 30);
    BTreeMap::from([
        ("arch", vec![std::env::consts::ARCH.to_owned()]),
        ("cpu.count", vec![cpu_count().to_string()]),
        ("gpu", gpus),
        ("memory_gb", memory_gb.iter().map(u64::to_string).collect()),
    ])
}

pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// Checks a machine with `facts` meets every requirement, saying what it lacks when it doesn't.
/// `what` names what's required, such as `the role gpu-worker`.
pub fn check(
    requirements: &[Requirement],
    sources: &Sources,
    facts: &BTreeMap<&str, Vec<String>>,
    what: &str,
) -> Result<(), String> {
    let unmet: Vec<String> = requirements
        .iter()
        .filter_map(|requirement| {
            let has = facts.get(requirement.fact).map_or(&[][..], Vec::as_slice);
            if requirement.check.met_by(has) {
                return None;
            }
            let has = match has {
                [] => "none".to_owned(),
                has => has.join(", "),
            };
            Some(format!(
                "  {}: {what} requires {}, this machine has {has} ({})",
                requirement.fact,
                requirement.check,
                sources.location(requirement.at)
            ))
        })
        .collect();
    if unmet.is_empty() {
        return Ok(());
    }
    Err(format!(
        "this machine doesn't fit {what}\n{}",
        unmet.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_are_read_from_the_inventory_with_each_gpu_vendor_once() {
        let inventory = serde_json::json!({
            "gpus": [{ "vendor": "nvidia" }, { "vendor": "intel" }, { "vendor": "nvidia" }],
            "memory": { "visible_bytes": 66899148800u64 },
        });
        let facts = of(&inventory);
        assert_eq!(facts["gpu"], ["intel", "nvidia"]);
        assert_eq!(facts["memory_gb"], ["62"]);
        let facts = of(&serde_json::json!({}));
        assert!(facts["gpu"].is_empty() && facts["memory_gb"].is_empty());
    }

    #[test]
    fn a_machine_that_lacks_a_requirement_is_told_what_and_where() {
        let mut sources = Sources::default();
        let file = sources.add(
            "roles/gpu-worker.toml",
            "[machine.requires]\ngpu = \"nvidia\"\nmemory_gb = { at_least = 64 }\narch = \"x86_64\"\n",
        );
        let at = |line_start: usize| wrath_eval::Span::new(file, line_start..line_start + 1);
        let requirements = [
            Requirement {
                fact: "gpu",
                check: wrath_eval::Check::Is("nvidia".into()),
                at: at(19),
            },
            Requirement {
                fact: "memory_gb",
                check: wrath_eval::Check::AtLeast(64),
                at: at(34),
            },
            Requirement {
                fact: "arch",
                check: wrath_eval::Check::Is("x86_64".into()),
                at: at(64),
            },
        ];
        let facts = BTreeMap::from([
            ("arch", vec!["x86_64".to_owned()]),
            ("gpu", vec!["amd".to_owned(), "intel".to_owned()]),
            ("memory_gb", vec![]),
        ]);

        let err = check(&requirements, &sources, &facts, "the role gpu-worker").unwrap_err();
        assert_eq!(
            err,
            "this machine doesn't fit the role gpu-worker\n  \
             gpu: the role gpu-worker requires nvidia, this machine has amd, intel \
             (roles/gpu-worker.toml:2:1)\n  \
             memory_gb: the role gpu-worker requires at least 64, this machine has none \
             (roles/gpu-worker.toml:3:1)"
        );
        let facts = BTreeMap::from([
            ("arch", vec!["x86_64".to_owned()]),
            ("gpu", vec!["nvidia".to_owned()]),
            ("memory_gb", vec!["126".to_owned()]),
        ]);
        assert_eq!(
            check(&requirements, &sources, &facts, "the role gpu-worker"),
            Ok(())
        );
    }

    #[test]
    fn every_fact_a_requirement_can_name_is_detected() {
        let facts = detect();
        let names: Vec<&str> = wrath_eval::FACTS.iter().map(|(name, _)| *name).collect();
        assert_eq!(facts.keys().copied().collect::<Vec<_>>(), names);
        assert_eq!(facts["arch"], [std::env::consts::ARCH]);
    }
}
