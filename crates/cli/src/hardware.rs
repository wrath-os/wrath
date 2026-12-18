//! `wrath status --inventory`: the machine's hardware inventory, in a few lines or as JSON.

use std::fmt::Write;

use serde_json::Value;

/// The inventory of the machine this runs on.
pub fn inventory() -> Value {
    wrath_inventory::read(&wrath_inventory::Machine::this())
}

/// The inventory in a few lines a person reads: one per part, with what couldn't be read last.
pub fn describe(report: &Value) -> String {
    let mut out = String::new();
    let mut line = |label: &str, text: String| {
        if !text.is_empty() {
            let _ = writeln!(out, "{label:<11}{text}");
        }
    };
    line("system", system(report));
    for cpu in array(&report["cpus"]) {
        let model = text(&cpu["model"]).unwrap_or("unknown CPU");
        line(
            "cpu",
            format!(
                "{model}, {} cores, {} threads",
                cpu["cores"], cpu["threads"]
            ),
        );
    }
    line("memory", memory(&report["memory"]));
    for gpu in array(&report["gpus"])
        .iter()
        .chain(array(&report["accelerators"]))
    {
        line("gpu", device(gpu));
    }
    for disk in array(&report["disks"]) {
        line("disk", self::disk(disk));
    }
    for interface in array(&report["interfaces"]) {
        line("interface", self::interface(interface));
    }
    line("security", security(&report["security"]));
    line(
        "devices",
        format!(
            "{} PCI, {} USB; `--json` lists them",
            array(&report["pci"]).len(),
            array(&report["usb"]).len()
        ),
    );
    for unread in array(&report["unread"]) {
        let what = text(&unread["what"]).unwrap_or_default();
        line(
            "unread",
            format!("{what}: {}", text(&unread["why"]).unwrap_or_default()),
        );
    }
    out
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

fn joined(parts: impl IntoIterator<Item = Option<String>>) -> String {
    parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

fn system(report: &Value) -> String {
    let system = &report["system"];
    let name = [text(&system["vendor"]), text(&system["model"])]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let firmware = &report["firmware"];
    let version = text(&firmware["version"]).map(|version| {
        let uefi = if firmware["uefi"] == true {
            " (UEFI)"
        } else {
            ""
        };
        format!("firmware {version}{uefi}")
    });
    joined([
        Some(name).filter(|name| !name.is_empty()),
        text(&system["chassis"]).map(str::to_owned),
        text(&system["serial"]).map(|serial| format!("serial {serial}")),
        version,
        text(&firmware["bmc"]["version"]).map(|version| format!("BMC {version}")),
    ])
}

/// Bytes as GB, which memory is sold in, or as MB below one.
fn gb(bytes: u64) -> String {
    let mb = bytes >> 20;
    if mb < 1024 {
        format!("{mb} MB")
    } else {
        format!("{} GB", (mb + 512) / 1024)
    }
}

fn memory(memory: &Value) -> String {
    let Some(visible) = memory["visible_bytes"].as_u64() else {
        return String::new();
    };
    let modules = array(&memory["modules"]);
    let mut text = format!("{} usable", gb(visible));
    if let Some(installed) = memory["installed_bytes"].as_u64() {
        let _ = write!(text, " of {} installed", gb(installed));
    }
    if let Some(first) = modules.first() {
        let kind = self::text(&first["kind"]).unwrap_or("memory");
        let speed = first["speed_mts"]
            .as_u64()
            .map(|s| format!("-{s}"))
            .unwrap_or_default();
        let size = first["size_bytes"].as_u64().map(gb).unwrap_or_default();
        let _ = write!(text, " in {} × {size} {kind}{speed}", modules.len());
    }
    text
}

fn device(gpu: &Value) -> String {
    let name = text(&gpu["name"])
        .or(text(&gpu["vendor"]))
        .unwrap_or("unknown");
    let details = joined([
        text(&gpu["driver"]).map(str::to_owned),
        gpu["memory_bytes"].as_u64().map(gb),
    ]);
    let details = if details.is_empty() {
        String::new()
    } else {
        format!(" ({details})")
    };
    format!(
        "{name}{details} at {}",
        text(&gpu["pci"]).unwrap_or_default()
    )
}

/// Bytes as disks are sold: in powers of ten.
fn size(bytes: u64) -> String {
    if bytes >= 1_000_000_000_000 {
        format!("{:.1} TB", bytes as f64 / 1e12)
    } else {
        format!("{} GB", bytes / 1_000_000_000)
    }
}

fn disk(disk: &Value) -> String {
    let health = &disk["health"];
    let health = health["passed"].as_bool().map(|passed| {
        joined([
            Some(if passed { "healthy" } else { "failing" }.to_owned()),
            health["temperature_c"].as_u64().map(|t| format!("{t}°C")),
            health["used_percent"]
                .as_u64()
                .map(|used| format!("{used}% worn")),
        ])
    });
    let what = format!(
        "{} {} {}",
        text(&disk["kind"]).unwrap_or_default(),
        text(&disk["media"]).unwrap_or_default(),
        disk["size_bytes"].as_u64().map(size).unwrap_or_default(),
    );
    format!(
        "{}: {}",
        text(&disk["name"]).unwrap_or_default(),
        joined([
            Some(what),
            text(&disk["model"]).map(str::to_owned),
            text(&disk["path"]).map(str::to_owned),
            health,
        ])
    )
}

fn interface(interface: &Value) -> String {
    let link = match interface["speed_mbps"].as_u64() {
        _ if interface["link"] != true => "no link".to_owned(),
        Some(speed) if speed >= 1000 => format!("up at {} Gb/s", speed / 1000),
        Some(speed) => format!("up at {speed} Mb/s"),
        None => "up".to_owned(),
    };
    let sriov = interface["sriov"]["total"]
        .as_u64()
        .map(|total| format!("SR-IOV {} of {total}", interface["sriov"]["enabled"]));
    // The switch port it's plugged into, as LLDP told.
    let neighbour = interface["lldp"][0].as_object().map(|neighbour| {
        let name = |key: &str| neighbour.get(key).and_then(Value::as_str).unwrap_or("?");
        format!("to {} port {}", name("system"), name("port"))
    });
    format!(
        "{}: {}",
        text(&interface["name"]).unwrap_or_default(),
        joined([
            text(&interface["kind"]).map(str::to_owned),
            text(&interface["driver"]).map(str::to_owned),
            text(&interface["address"]).map(str::to_owned),
            Some(link),
            text(&interface["path"]).map(str::to_owned),
            sriov,
            neighbour,
        ])
    )
}

fn security(security: &Value) -> String {
    let flag = |value: &Value, name: &str| match value.as_bool() {
        Some(true) => Some(format!("{name} on")),
        Some(false) => Some(format!("{name} off")),
        None => None,
    };
    joined([
        Some(match text(&security["tpm"]["version"]) {
            Some(version) => format!("TPM {version}"),
            None if security["tpm"].is_object() => "a TPM".to_owned(),
            None => "no TPM".to_owned(),
        }),
        flag(&security["secure_boot"], "Secure Boot"),
        flag(&security["iommu"]["enabled"], "IOMMU"),
    ])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_inventory_reads_as_a_line_per_part_with_what_couldnt_be_read_last() {
        let report = json!({
            "system": { "vendor": "Framework", "model": "Laptop 13", "chassis": "laptop" },
            "firmware": { "version": "03.05", "uefi": true, "bmc": null },
            "security": {
                "tpm": { "version": "2.0" }, "secure_boot": false,
                "iommu": { "enabled": true, "groups": 20 },
            },
            "cpus": [{ "model": "AMD Ryzen 7 7840U", "cores": 8, "threads": 16 }],
            "memory": {
                "visible_bytes": 65011712000u64, "installed_bytes": 68719476736u64,
                "modules": [
                    { "size_bytes": 34359738368u64, "kind": "DDR5", "speed_mts": 5600 },
                    { "size_bytes": 34359738368u64, "kind": "DDR5", "speed_mts": 5600 },
                ],
            },
            "gpus": [{ "pci": "0000:c1:00.0", "vendor": "amd", "name": "Phoenix1",
                       "driver": "amdgpu", "memory_bytes": 536870912 }],
            "accelerators": [],
            "disks": [{ "name": "nvme0n1", "kind": "nvme", "media": "ssd",
                        "size_bytes": 4000787030016u64, "model": "CT4000T500SSD3",
                        "path": "pci-0000:c1:00.0-nvme-1",
                        "health": { "passed": true, "temperature_c": 41, "used_percent": 3 } }],
            "interfaces": [{ "name": "wlan0", "kind": "wifi", "driver": "mt7921e",
                             "address": "aa:bb:cc:dd:ee:ff", "link": true, "speed_mbps": null,
                             "sriov": null }],
            "pci": [{}, {}],
            "usb": [{}],
            "unread": [{ "what": "memory.modules", "why": "reading SMBIOS tables needs root" }],
        });
        assert_eq!(
            describe(&report),
            "system     Framework Laptop 13, laptop, firmware 03.05 (UEFI)
cpu        AMD Ryzen 7 7840U, 8 cores, 16 threads
memory     61 GB usable of 64 GB installed in 2 × 32 GB DDR5-5600
gpu        Phoenix1 (amdgpu, 512 MB) at 0000:c1:00.0
disk       nvme0n1: nvme ssd 4.0 TB, CT4000T500SSD3, pci-0000:c1:00.0-nvme-1, healthy, 41°C, \
3% worn
interface  wlan0: wifi, mt7921e, aa:bb:cc:dd:ee:ff, up
security   TPM 2.0, Secure Boot off, IOMMU on
devices    2 PCI, 1 USB; `--json` lists them
unread     memory.modules: reading SMBIOS tables needs root
"
        );
    }
}
