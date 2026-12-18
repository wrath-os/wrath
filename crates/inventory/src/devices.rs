//! PCI and USB devices, and the GPUs and accelerators among them.

use serde_json::{Value, json};

use crate::{Machine, Unread, link_name, number};

const PCI: &str = "/sys/bus/pci/devices";
const USB: &str = "/sys/bus/usb/devices";

/// Where hwdata's list of PCI vendors and devices is, on a wrath system and elsewhere.
const PCI_IDS: [&str; 2] = [
    "/run/system/share/hwdata/pci.ids",
    "/usr/share/hwdata/pci.ids",
];

/// The names of PCI vendors and devices, when the system has the list.
#[derive(Default)]
pub struct Ids(String);

impl Ids {
    pub fn read(machine: &Machine) -> Self {
        let text = PCI_IDS
            .iter()
            .find_map(|path| std::fs::read(machine.path(path)).ok());
        Self(
            text.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default(),
        )
    }

    /// The vendor's name, and the device's when it's listed.
    pub fn names(&self, vendor: &str, device: &str) -> (Option<String>, Option<String>) {
        let mut lines = self.0.lines().skip_while(|line| !is_entry(line, vendor));
        let Some(line) = lines.next() else {
            return (None, None);
        };
        let vendor_name = line[vendor.len()..].trim().to_owned();
        let device_name = lines
            .take_while(|line| line.starts_with('\t') || line.starts_with('#'))
            .find_map(|line| {
                let line = line
                    .strip_prefix('\t')
                    .filter(|line| !line.starts_with('\t'))?;
                is_entry(line, device).then(|| line[device.len()..].trim().to_owned())
            });
        (Some(vendor_name), device_name)
    }
}

/// Whether a line of the list starts with `id` and then its name.
fn is_entry(line: &str, id: &str) -> bool {
    line.strip_prefix(id)
        .is_some_and(|rest| rest.starts_with(' '))
}

/// A sysfs hex field such as `0x10de`, without its prefix.
fn hex(machine: &Machine, device: &str, file: &str) -> Option<String> {
    let text = machine.text(&format!("{device}/{file}"))?;
    Some(text.trim_start_matches("0x").to_lowercase())
}

/// Every PCI device, by address.
pub fn pci(machine: &Machine, ids: &Ids) -> Vec<Value> {
    machine
        .names(PCI)
        .into_iter()
        .map(|address| {
            let dir = format!("{PCI}/{address}");
            let vendor_id = hex(machine, &dir, "vendor").unwrap_or_default();
            let device_id = hex(machine, &dir, "device").unwrap_or_default();
            let (vendor, name) = ids.names(&vendor_id, &device_id);
            json!({
                "address": address,
                "class": hex(machine, &dir, "class"),
                "vendor_id": vendor_id,
                "device_id": device_id,
                "vendor": vendor,
                "name": name,
                "subsystem": {
                    "vendor_id": hex(machine, &dir, "subsystem_vendor"),
                    "device_id": hex(machine, &dir, "subsystem_device"),
                },
                "driver": link_name(&machine.path(&format!("{dir}/driver"))),
                "numa_node": number(machine.text(&format!("{dir}/numa_node"))),
                "iommu_group": link_name(&machine.path(&format!("{dir}/iommu_group"))),
            })
        })
        .collect()
}

fn of_class<'a>(pci: &'a [Value], class: &str) -> impl Iterator<Item = &'a Value> {
    pci.iter().filter(move |device| {
        device["class"]
            .as_str()
            .is_some_and(|c| c.starts_with(class))
    })
}

/// The make of a PCI vendor, as requirements and profiles match it.
fn make(vendor_id: &str) -> String {
    match vendor_id {
        "10de" => "nvidia",
        "1002" | "1022" => "amd",
        "8086" => "intel",
        "1af4" => "virtio",
        "1234" => "qemu",
        "15ad" => "vmware",
        "1414" => "microsoft",
        other => other,
    }
    .to_owned()
}

/// The display controllers, with their memory where the driver says or `nvidia-smi` can.
pub fn gpus(machine: &Machine, pci: &[Value], unread: &mut Unread) -> Vec<Value> {
    let mut nvidia: Option<Result<String, String>> = None;
    of_class(pci, "03")
        .map(|device| {
            let address = device["address"].as_str().unwrap_or_default();
            let vendor_id = device["vendor_id"].as_str().unwrap_or_default();
            let driver = device["driver"].as_str();
            let make = make(vendor_id);
            let dir = format!("{PCI}/{address}");
            let mut name = device["name"].as_str().map(str::to_owned);
            let unknown = || match driver {
                Some(driver) => format!("the {driver} driver doesn't say"),
                None => "no driver is bound to it".to_owned(),
            };
            let memory = match (make.as_str(), driver) {
                ("amd", Some("amdgpu")) => {
                    number(machine.text(&format!("{dir}/mem_info_vram_total"))).ok_or_else(unknown)
                }
                ("nvidia", Some("nvidia")) => {
                    let query = nvidia.get_or_insert_with(|| {
                        machine.run(
                            "nvidia-smi",
                            &[
                                "--query-gpu=pci.bus_id,memory.total,name",
                                "--format=csv,noheader,nounits",
                            ],
                        )
                    });
                    match query {
                        Ok(table) => nvidia_row(table, address)
                            .map(|(memory, model)| {
                                name = Some(model);
                                memory
                            })
                            .ok_or_else(|| "`nvidia-smi` doesn't list it".to_owned()),
                        Err(why) => Err(why.clone()),
                    }
                }
                _ => Err(unknown()),
            };
            let memory_bytes = memory
                .map_err(|why| unread.add(format!("gpus.{address}.memory_bytes"), why))
                .ok();
            json!({
                "pci": address,
                "vendor": make,
                "name": name,
                "driver": driver,
                "memory_bytes": memory_bytes,
            })
        })
        .collect()
}

/// The memory in bytes and the name `nvidia-smi` gave for the GPU at `address`. It writes
/// addresses with an eight-digit domain and in capitals, and memory in MiB.
fn nvidia_row(table: &str, address: &str) -> Option<(u64, String)> {
    table.lines().find_map(|line| {
        let mut fields = line.split(',').map(str::trim);
        let bus = fields.next()?.to_lowercase();
        let (domain, rest) = bus.split_once(':')?;
        let (want_domain, want_rest) = address.split_once(':')?;
        let same = rest == want_rest
            && u32::from_str_radix(domain, 16).ok() == u32::from_str_radix(want_domain, 16).ok();
        if !same {
            return None;
        }
        let mib: u64 = fields.next()?.parse().ok()?;
        Some((mib << 20, fields.next()?.to_owned()))
    })
}

/// Processing accelerators: PCI class 0x12, such as NPUs and inference cards.
pub fn accelerators(pci: &[Value]) -> Vec<Value> {
    of_class(pci, "12")
        .map(|device| {
            json!({
                "pci": device["address"],
                "vendor": make(device["vendor_id"].as_str().unwrap_or_default()),
                "name": device["name"],
                "driver": device["driver"],
            })
        })
        .collect()
}

/// Every USB device but the hubs the kernel provides.
pub fn usb(machine: &Machine) -> Vec<Value> {
    machine
        .names(USB)
        .into_iter()
        .filter_map(|name| {
            let dir = format!("{USB}/{name}");
            let text = |file: &str| machine.text(&format!("{dir}/{file}"));
            let vendor_id = text("idVendor")?;
            // The Linux Foundation's: the root hubs.
            if vendor_id == "1d6b" {
                return None;
            }
            Some(json!({
                "port": name,
                "vendor_id": vendor_id,
                "product_id": text("idProduct"),
                "manufacturer": text("manufacturer"),
                "product": text("product"),
                "speed_mbps": number(text("speed")),
            }))
        })
        .collect()
}
