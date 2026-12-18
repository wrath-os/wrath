//! The SMBIOS tables the kernel shows under `/sys/firmware/dmi/entries`, for what sysfs doesn't
//! say elsewhere: the memory modules and the BMC.

use std::io::ErrorKind;

use serde_json::{Value, json};

use crate::{Machine, Unread, meaningful};

const ENTRIES: &str = "/sys/firmware/dmi/entries";

/// One SMBIOS structure: its formatted part and the strings after it.
pub struct Structure {
    formatted: Vec<u8>,
    strings: Vec<String>,
}

impl Structure {
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let length = usize::from(*raw.get(1)?);
        let formatted = raw.get(..length)?.to_vec();
        let strings = raw[length..]
            .split(|&byte| byte == 0)
            .take_while(|string| !string.is_empty())
            .map(|string| String::from_utf8_lossy(string).into_owned())
            .collect();
        Some(Self { formatted, strings })
    }

    fn byte(&self, offset: usize) -> Option<u8> {
        self.formatted.get(offset).copied()
    }

    fn word(&self, offset: usize) -> Option<u16> {
        let bytes = self.formatted.get(offset..offset + 2)?;
        Some(u16::from_le_bytes(bytes.try_into().ok()?))
    }

    fn dword(&self, offset: usize) -> Option<u32> {
        let bytes = self.formatted.get(offset..offset + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    /// The string the byte at `offset` refers to; strings count from one.
    fn string(&self, offset: usize) -> Option<String> {
        let index = usize::from(self.byte(offset)?).checked_sub(1)?;
        meaningful(self.strings.get(index)?)
    }
}

/// Every structure of a type, or why they can't be read.
fn entries(machine: &Machine, kind: u8) -> Result<Vec<Structure>, String> {
    let dir = machine.path(ENTRIES);
    if !dir.is_dir() {
        // The kernel shows a few fields of the tables in /sys/class/dmi without the rest.
        let why = if machine.path(crate::DMI).is_dir() {
            "the kernel is built without DMI_SYSFS, which shows the SMBIOS tables"
        } else {
            "the firmware has no SMBIOS tables"
        };
        return Err(why.to_owned());
    }
    let prefix = format!("{kind}-");
    let mut structures = Vec::new();
    for name in machine.names(ENTRIES) {
        if !name.starts_with(&prefix) {
            continue;
        }
        match std::fs::read(dir.join(&name).join("raw")) {
            Ok(raw) => structures.extend(Structure::parse(&raw)),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                return Err("reading SMBIOS tables needs root".to_owned());
            }
            Err(e) => return Err(format!("reading {ENTRIES}/{name}: {e}")),
        }
    }
    Ok(structures)
}

/// The installed memory modules, one per slot that has one, or why they can't be read.
pub fn memory_modules(machine: &Machine) -> Result<Vec<Value>, String> {
    Ok(entries(machine, 17)?
        .iter()
        .filter_map(memory_module)
        .collect())
}

/// A memory device (type 17), or nothing for an empty slot.
pub fn memory_module(device: &Structure) -> Option<Value> {
    // In MiB, or KiB with the top bit set, or MiB in a wider field past 32 GiB.
    let size_bytes = match device.word(0x0C)? {
        0 | 0xFFFF => return None,
        0x7FFF => u64::from(device.dword(0x1C)? & 0x7FFF_FFFF) << 20,
        kib if kib & 0x8000 != 0 => u64::from(kib & 0x7FFF) << 10,
        mib => u64::from(mib) << 20,
    };
    let speed = |offset| {
        device
            .word(offset)
            .filter(|&speed| speed != 0 && speed != 0xFFFF)
    };
    Some(json!({
        "slot": device.string(0x10),
        "bank": device.string(0x11),
        "size_bytes": size_bytes,
        "form": device.byte(0x0E).map(form_factor),
        "kind": device.byte(0x12).map(memory_kind),
        "speed_mts": speed(0x15),
        "configured_mts": speed(0x20),
        "manufacturer": device.string(0x17),
        "serial": device.string(0x18),
        "part": device.string(0x1A),
    }))
}

fn form_factor(byte: u8) -> &'static str {
    match byte {
        0x09 => "dimm",
        0x0B => "soldered",
        0x0D => "sodimm",
        0x10 => "fb-dimm",
        0x11 => "die",
        0x12 => "camm",
        _ => "other",
    }
}

fn memory_kind(byte: u8) -> &'static str {
    match byte {
        0x07 => "RAM",
        0x12 => "DDR",
        0x13 => "DDR2",
        0x18 => "DDR3",
        0x1A => "DDR4",
        0x1B => "LPDDR",
        0x1C => "LPDDR2",
        0x1D => "LPDDR3",
        0x1E => "LPDDR4",
        0x1F => "NVDIMM",
        0x20 => "HBM",
        0x21 => "HBM2",
        0x22 => "DDR5",
        0x23 => "LPDDR5",
        0x24 => "HBM3",
        _ => "other",
    }
}

/// The BMC an IPMI device record (type 38) describes, with its firmware version when `ipmitool`
/// can ask it.
pub fn bmc(machine: &Machine, unread: &mut Unread) -> Value {
    let devices = match entries(machine, 38) {
        Ok(devices) => devices,
        Err(why) => {
            unread.add("firmware.bmc", why);
            return Value::Null;
        }
    };
    let Some(device) = devices.first() else {
        return Value::Null;
    };
    let interface = match device.byte(0x04) {
        Some(1) => "KCS",
        Some(2) => "SMIC",
        Some(3) => "BT",
        Some(4) => "SSIF",
        _ => "unknown",
    };
    let ipmi = device
        .byte(0x05)
        .map(|revision| format!("{}.{}", revision >> 4, revision & 0x0F));
    let version = match machine.run("ipmitool", &["mc", "info"]) {
        Ok(info) => info.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "Firmware Revision").then(|| value.trim().to_owned())
        }),
        Err(why) => {
            unread.add("firmware.bmc.version", why);
            None
        }
    };
    json!({ "interface": interface, "ipmi": ipmi, "version": version })
}
