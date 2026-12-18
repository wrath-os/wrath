//! Disks: what they are, where they're plugged in and how healthy they are.

use serde_json::{Value, json};

use crate::{Machine, Unread, number, udev};

const BLOCK: &str = "/sys/block";

/// Every disk the machine has. Virtual block devices (loop, device mapper, RAID, zram) and
/// optical drives are left out, since they aren't hardware or don't hold a system.
pub fn disks(machine: &Machine, unread: &mut Unread) -> Vec<Value> {
    machine
        .names(BLOCK)
        .into_iter()
        .filter(|name| !name.starts_with("sr"))
        .filter(|name| machine.path(&format!("{BLOCK}/{name}/device")).exists())
        .filter_map(|name| disk(machine, &name, unread))
        .collect()
}

fn disk(machine: &Machine, name: &str, unread: &mut Unread) -> Option<Value> {
    let dir = format!("{BLOCK}/{name}");
    let text = |file: &str| machine.text(&format!("{dir}/{file}"));
    let size_bytes = number(text("size"))? * 512;
    if size_bytes == 0 {
        return None;
    }
    let kind = kind(machine, name);
    let props = text("dev")
        .map(|id| udev(machine, &format!("b{id}")))
        .unwrap_or_default();
    let prop = |key: &str| props.get(key).cloned();
    let rotational = kind != "nvme" && text("queue/rotational").as_deref() == Some("1");
    let health = if kind == "virtio" {
        unread.add(
            format!("disks.{name}.health"),
            "virtio disks don't report their health",
        );
        Value::Null
    } else {
        health(machine, name, unread)
    };
    Some(json!({
        "name": name,
        "kind": kind,
        "media": if rotational { "hdd" } else { "ssd" },
        "size_bytes": size_bytes,
        "model": prop("ID_MODEL").or_else(|| text("device/model")),
        "serial": prop("ID_SERIAL_SHORT")
            .or_else(|| text("device/serial"))
            .or_else(|| text("serial")),
        "firmware": prop("ID_REVISION").or_else(|| text("device/firmware_rev")),
        "wwn": prop("ID_WWN"),
        "path": prop("ID_PATH"),
        "removable": text("removable").as_deref() == Some("1"),
        "health": health,
    }))
}

/// How a disk is attached, as disk layouts ask for it: `nvme`, `sata`, `sas`, `virtio`, `usb`,
/// `mmc` or `scsi`.
fn kind(machine: &Machine, name: &str) -> &'static str {
    if name.starts_with("nvme") {
        return "nvme";
    }
    if name.starts_with("vd") {
        return "virtio";
    }
    if name.starts_with("mmcblk") {
        return "mmc";
    }
    let device = std::fs::canonicalize(machine.path(&format!("{BLOCK}/{name}")))
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    if device.contains("/usb") {
        "usb"
    } else if device.contains("/ata") {
        "sata"
    } else if device.contains("/end_device-") || device.contains("/sas_") {
        "sas"
    } else {
        "scsi"
    }
}

/// What smartctl says of a disk's health.
fn health(machine: &Machine, name: &str, unread: &mut Unread) -> Value {
    let what = format!("disks.{name}.health");
    let device = format!("/dev/{name}");
    let report = match machine.run("smartctl", &["--json", "-H", "-A", &device]) {
        Ok(report) => report,
        Err(why) => {
            unread.add(what, why);
            return Value::Null;
        }
    };
    let Ok(report) = serde_json::from_str::<Value>(&report) else {
        unread.add(what, "smartctl printed something other than JSON");
        return Value::Null;
    };
    let passed = &report["smart_status"]["passed"];
    if passed.is_null() {
        let why = report["smartctl"]["messages"][0]["string"]
            .as_str()
            .unwrap_or("smartctl couldn't read it");
        unread.add(what, why);
        return Value::Null;
    }
    json!({
        "passed": passed,
        "temperature_c": report["temperature"]["current"],
        "power_on_hours": report["power_on_time"]["hours"],
        "used_percent": report["nvme_smart_health_information_log"]["percentage_used"],
    })
}
