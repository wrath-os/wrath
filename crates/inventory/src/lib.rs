//! Everything a machine can tell about its hardware, as one versioned JSON report: the system and
//! its firmware, CPUs, memory, GPUs, disks, interfaces and every PCI and USB device. It's read
//! from what the kernel and udev show, the same from an installer as from an installed system.
//! What can't be read is listed under `unread`, with the reason.

mod cpu;
mod devices;
mod disks;
pub mod matching;
mod net;
mod smbios;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// The report's format. A reader can rely on what a format has, and on newer formats only adding
/// to it.
pub const FORMAT: u64 = 1;

/// Runs a program for what the kernel doesn't show, such as a disk's health, and returns what it
/// printed, or why it printed nothing.
pub type Run = dyn Fn(&str, &[&str]) -> Result<String, String>;

/// A machine to read: a root with its `/sys`, `/proc` and `/run/udev`, and how to run programs.
pub struct Machine {
    root: PathBuf,
    run: Box<Run>,
}

impl Machine {
    /// The machine this runs on.
    pub fn this() -> Self {
        Self::at("/", Box::new(run_installed))
    }

    /// A machine whose files are under `root`, running programs with `run`.
    pub fn at(root: impl Into<PathBuf>, run: Box<Run>) -> Self {
        Self {
            root: root.into(),
            run,
        }
    }

    fn path(&self, absolute: &str) -> PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }

    /// A file's text, trimmed, or nothing when it's missing, empty or a placeholder the firmware
    /// left in.
    fn text(&self, absolute: &str) -> Option<String> {
        meaningful(&std::fs::read_to_string(self.path(absolute)).ok()?)
    }

    /// The names in a directory, sorted, or none when it's missing.
    fn names(&self, absolute: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.path(absolute)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        names.sort_by_key(|name| natural(name));
        names
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        (self.run)(program, args)
    }
}

/// Reads the whole report from `machine`.
pub fn read(machine: &Machine) -> Value {
    let mut unread = Unread::default();
    let ids = devices::Ids::read(machine);
    let pci = devices::pci(machine, &ids);
    json!({
        "format": FORMAT,
        "arch": std::env::consts::ARCH,
        "system": system(machine, &mut unread),
        "firmware": firmware(machine, &mut unread),
        "security": security(machine),
        "cpus": cpu::cpus(machine),
        "numa": cpu::numa(machine),
        "memory": cpu::memory(machine, &mut unread),
        "gpus": devices::gpus(machine, &pci, &mut unread),
        "accelerators": devices::accelerators(&pci),
        "disks": disks::disks(machine, &mut unread),
        "interfaces": net::interfaces(machine, &mut unread),
        "pci": pci,
        "usb": devices::usb(machine),
        "unread": unread.into_value(),
    })
}

/// What couldn't be read, by where it would be in the report, with why.
#[derive(Default)]
struct Unread(BTreeMap<String, String>);

impl Unread {
    fn add(&mut self, what: impl Into<String>, why: impl Into<String>) {
        self.0.insert(what.into(), why.into());
    }

    fn into_value(self) -> Value {
        Value::Array(
            self.0
                .into_iter()
                .map(|(what, why)| json!({ "what": what, "why": why }))
                .collect(),
        )
    }
}

const DMI: &str = "/sys/class/dmi/id";

/// The machine as its firmware names it.
fn system(machine: &Machine, unread: &mut Unread) -> Value {
    if !machine.path(DMI).is_dir() {
        unread.add("system", "the firmware has no SMBIOS tables");
        return Value::Null;
    }
    let mut dmi = |file: &str, what: &str| dmi_field(machine, file, what, unread);
    json!({
        "vendor": dmi("sys_vendor", "system.vendor"),
        "model": dmi("product_name", "system.model"),
        "version": dmi("product_version", "system.version"),
        "family": dmi("product_family", "system.family"),
        "sku": dmi("product_sku", "system.sku"),
        "serial": dmi("product_serial", "system.serial"),
        "uuid": dmi("product_uuid", "system.uuid"),
        "board": {
            "vendor": dmi("board_vendor", "system.board.vendor"),
            "model": dmi("board_name", "system.board.model"),
            "serial": dmi("board_serial", "system.board.serial"),
        },
        "chassis": machine.text(&format!("{DMI}/chassis_type")).map(|kind| chassis(&kind)),
    })
}

/// A DMI field, saying so in `unread` when it needs root to read.
fn dmi_field(machine: &Machine, file: &str, what: &str, unread: &mut Unread) -> Value {
    let path = machine.path(&format!("{DMI}/{file}"));
    match std::fs::read_to_string(&path) {
        Ok(text) => meaningful(&text).map_or(Value::Null, Value::from),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            unread.add(what, "reading it needs root");
            Value::Null
        }
        Err(_) => Value::Null,
    }
}

/// The SMBIOS chassis type, by name where it's a common one.
fn chassis(kind: &str) -> String {
    match kind {
        "1" | "2" => "other",
        "3" | "4" | "6" | "7" => "desktop",
        "8" | "9" | "10" | "14" | "31" | "32" => "laptop",
        "13" => "all-in-one",
        "17" | "23" | "28" => "server",
        "30" => "tablet",
        "35" | "36" => "mini",
        other => return format!("type {other}"),
    }
    .to_owned()
}

/// The firmware, and the BMC when there is one.
fn firmware(machine: &Machine, unread: &mut Unread) -> Value {
    let text = |file: &str| machine.text(&format!("{DMI}/{file}"));
    json!({
        "vendor": text("bios_vendor"),
        "version": text("bios_version"),
        "date": text("bios_date"),
        "uefi": machine.path("/sys/firmware/efi").is_dir(),
        "bmc": smbios::bmc(machine, unread),
    })
}

const EFI_GLOBAL: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// The TPM, Secure Boot and the IOMMU.
fn security(machine: &Machine) -> Value {
    let tpm = machine.path("/sys/class/tpm/tpm0").exists().then(|| {
        match machine
            .text("/sys/class/tpm/tpm0/tpm_version_major")
            .as_deref()
        {
            Some("2") => json!({ "version": "2.0" }),
            Some("1") => json!({ "version": "1.2" }),
            _ => json!({ "version": null }),
        }
    });
    let efi_flag = |name: &str| {
        let path = machine.path(&format!("/sys/firmware/efi/efivars/{name}-{EFI_GLOBAL}"));
        // Four bytes of attributes, then the value.
        std::fs::read(path)
            .ok()
            .and_then(|bytes| bytes.get(4).map(|&byte| byte == 1))
    };
    let groups = machine.names("/sys/kernel/iommu_groups").len();
    json!({
        "tpm": tpm,
        "secure_boot": efi_flag("SecureBoot"),
        "setup_mode": efi_flag("SetupMode"),
        "iommu": {
            "enabled": !machine.names("/sys/class/iommu").is_empty(),
            "groups": groups,
        },
    })
}

/// `text` trimmed, unless it's empty or one of the placeholders firmware leaves in fields nobody
/// filled in.
fn meaningful(text: &str) -> Option<String> {
    const PLACEHOLDERS: [&str; 8] = [
        "To Be Filled By O.E.M.",
        "To be filled by O.E.M.",
        "Default string",
        "Not Specified",
        "Not Applicable",
        "System Product Name",
        "System manufacturer",
        "0123456789",
    ];
    let text = text.trim().trim_matches('\0').trim();
    (!text.is_empty() && !PLACEHOLDERS.contains(&text)).then(|| text.to_owned())
}

/// Sorts `cpu10` after `cpu9`.
fn natural(name: &str) -> (String, u64) {
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (stem, number) = name.split_at(name.len() - digits);
    (stem.to_owned(), number.parse().unwrap_or(0))
}

/// The last part of what the link at `path` points to, such as a device's driver.
fn link_name(path: &Path) -> Option<String> {
    let target = std::fs::read_link(path).ok()?;
    Some(target.file_name()?.to_str()?.to_owned())
}

fn number(text: Option<String>) -> Option<u64> {
    text?.trim().parse().ok()
}

/// udev's properties of a device, from its database under `/run/udev/data`.
fn udev(machine: &Machine, id: &str) -> BTreeMap<String, String> {
    let Some(text) = machine.text(&format!("/run/udev/data/{id}")) else {
        return BTreeMap::new();
    };
    text.lines()
        .filter_map(|line| line.strip_prefix("E:")?.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// Runs a program from `PATH`: what [`Machine::this`] runs programs with.
pub fn run_installed(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program).args(args).output().map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            format!("`{program}` isn't installed")
        } else {
            format!("`{program}` couldn't run: {e}")
        }
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    // Some, like smartctl, say what they found in their exit status and print it all the same.
    if !stdout.trim().is_empty() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let why = stderr.lines().next().unwrap_or("it printed nothing");
    Err(format!("`{program}` failed: {why}"))
}

#[cfg(test)]
mod tests;
