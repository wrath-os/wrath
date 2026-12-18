//! CPUs by socket, NUMA nodes and memory.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::{Machine, Unread, number, smbios};

const CPUS: &str = "/sys/devices/system/cpu";

/// One entry per socket: its make and model, cores, threads and flags.
pub fn cpus(machine: &Machine) -> Vec<Value> {
    let info = cpuinfo(machine);
    // Per socket: its cores, its threads, and a thread to read the model from.
    let mut sockets: BTreeMap<u64, (BTreeSet<u64>, usize, usize)> = BTreeMap::new();
    for name in machine.names(CPUS) {
        let Some(index) = name
            .strip_prefix("cpu")
            .and_then(|n| n.parse::<usize>().ok())
        else {
            continue;
        };
        let topology = |file: &str| number(machine.text(&format!("{CPUS}/{name}/topology/{file}")));
        let socket = topology("physical_package_id").unwrap_or(0);
        let core = topology("core_id").unwrap_or(index as u64);
        let (cores, threads, first) = sockets.entry(socket).or_insert((BTreeSet::new(), 0, index));
        cores.insert(core);
        *threads += 1;
        *first = (*first).min(index);
    }
    sockets
        .into_iter()
        .map(|(socket, (cores, threads, first))| {
            let fields = info.get(&first).cloned().unwrap_or_default();
            let field = |keys: &[&str]| keys.iter().find_map(|key| fields.get(*key).cloned());
            let flags: Vec<&str> = fields
                .get("flags")
                .or_else(|| fields.get("Features"))
                .map(|flags| flags.split_whitespace().collect())
                .unwrap_or_default();
            json!({
                "socket": socket,
                "vendor": field(&["vendor_id", "CPU implementer"]).map(|v| vendor(&v)),
                "model": field(&["model name", "Model", "Hardware"]),
                "cores": cores.len(),
                "threads": threads,
                "flags": flags,
            })
        })
        .collect()
}

/// `/proc/cpuinfo`, by processor number.
fn cpuinfo(machine: &Machine) -> BTreeMap<usize, BTreeMap<String, String>> {
    let text = machine.text("/proc/cpuinfo").unwrap_or_default();
    let mut processors = BTreeMap::new();
    for block in text.split("\n\n") {
        let fields: BTreeMap<String, String> = block
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
            .collect();
        if let Some(index) = fields.get("processor").and_then(|n| n.parse().ok()) {
            processors.insert(index, fields);
        }
    }
    processors
}

/// The make, as requirements and profiles match it.
fn vendor(id: &str) -> String {
    match id {
        "AuthenticAMD" => "amd",
        "GenuineIntel" => "intel",
        "0x41" => "arm",
        "0x61" => "apple",
        "0x48" => "hisilicon",
        "0xc0" => "ampere",
        "0x51" => "qualcomm",
        other => other,
    }
    .to_owned()
}

const NODES: &str = "/sys/devices/system/node";

/// The NUMA nodes, with their CPUs and memory.
pub fn numa(machine: &Machine) -> Vec<Value> {
    machine
        .names(NODES)
        .into_iter()
        .filter_map(|name| {
            let node: u64 = name.strip_prefix("node")?.parse().ok()?;
            let memory_bytes = machine
                .text(&format!("{NODES}/{name}/meminfo"))
                .and_then(|text| kib_of(&text, "MemTotal:"))
                .map(|kib| kib << 10);
            Some(json!({
                "node": node,
                "cpus": machine.text(&format!("{NODES}/{name}/cpulist")),
                "memory_bytes": memory_bytes,
            }))
        })
        .collect()
}

/// The memory the kernel sees, what's installed and the modules it's in.
pub fn memory(machine: &Machine, unread: &mut Unread) -> Value {
    let visible_bytes = machine
        .text("/proc/meminfo")
        .and_then(|text| kib_of(&text, "MemTotal:"))
        .map(|kib| kib << 10);
    let modules = smbios::memory_modules(machine).unwrap_or_else(|why| {
        unread.add("memory.modules", why);
        Vec::new()
    });
    let installed_bytes = modules
        .iter()
        .map(|module| module["size_bytes"].as_u64())
        .sum::<Option<u64>>()
        .filter(|&total| total > 0);
    json!({
        "visible_bytes": visible_bytes,
        "installed_bytes": installed_bytes,
        "modules": modules,
    })
}

/// The kB after `label` on a line of a meminfo file, which may start with `Node N`.
fn kib_of(text: &str, label: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (_, rest) = line.split_once(label)?;
        rest.trim().strip_suffix("kB")?.trim().parse().ok()
    })
}
