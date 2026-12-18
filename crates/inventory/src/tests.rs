use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use serde_json::{Value, json};

use super::*;

fn write(root: &Path, path: &str, text: impl AsRef<[u8]>) {
    let path = root.join(path.trim_start_matches('/'));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    wrath_whole::draft::write(path, text).unwrap();
}

fn dir(root: &Path, path: &str) -> PathBuf {
    let path = root.join(path.trim_start_matches('/'));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn link(root: &Path, path: &str, target: &Path) {
    let path = root.join(path.trim_start_matches('/'));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(target, path).unwrap();
}

/// A machine under `root` where no program is installed.
fn bare(root: &Path) -> Machine {
    Machine::at(
        root,
        Box::new(|program, _| Err(format!("`{program}` isn't installed"))),
    )
}

fn unread(report: &Value) -> Vec<(String, String)> {
    report["unread"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let field = |key: &str| entry[key].as_str().unwrap().to_owned();
            (field("what"), field("why"))
        })
        .collect()
}

fn why<'a>(unread: &'a [(String, String)], what: &str) -> Option<&'a str> {
    unread
        .iter()
        .find(|(w, _)| w == what)
        .map(|(_, why)| why.as_str())
}

/// A raw SMBIOS memory device: its formatted part with sizes at their offsets, then its strings.
fn memory_device(size: u16, extended_mb: u32, strings: &[&str]) -> Vec<u8> {
    let mut formatted = vec![0u8; 0x28];
    formatted[0] = 17;
    formatted[1] = 0x28;
    formatted[0x0C..0x0E].copy_from_slice(&size.to_le_bytes());
    formatted[0x0E] = 0x0D;
    formatted[0x10] = 1;
    formatted[0x11] = 2;
    formatted[0x12] = 0x22;
    formatted[0x15..0x17].copy_from_slice(&5600u16.to_le_bytes());
    formatted[0x17] = 3;
    formatted[0x18] = 4;
    formatted[0x1A] = 5;
    formatted[0x1C..0x20].copy_from_slice(&extended_mb.to_le_bytes());
    formatted[0x20..0x22].copy_from_slice(&5200u16.to_le_bytes());
    for string in strings {
        formatted.extend_from_slice(string.as_bytes());
        formatted.push(0);
    }
    formatted.push(0);
    formatted
}

#[test]
fn a_memory_module_reads_its_size_kind_speeds_and_names_and_an_empty_slot_is_left_out() {
    let strings = [
        "DIMM A1",
        "BANK 0",
        "Micron",
        "E1A2B3C4",
        "  CT32G56C46S5.M16B1  ",
    ];
    let module = smbios::Structure::parse(&memory_device(32768 / 2, 0, &strings)).unwrap();
    assert_eq!(
        smbios::memory_module(&module).unwrap(),
        json!({
            "slot": "DIMM A1", "bank": "BANK 0", "size_bytes": 17179869184u64, "form": "sodimm",
            "kind": "DDR5", "speed_mts": 5600, "configured_mts": 5200, "manufacturer": "Micron",
            "serial": "E1A2B3C4", "part": "CT32G56C46S5.M16B1",
        })
    );

    let big = smbios::Structure::parse(&memory_device(0x7FFF, 65536, &strings)).unwrap();
    assert_eq!(
        smbios::memory_module(&big).unwrap()["size_bytes"],
        68719476736u64
    );

    let in_kib = smbios::Structure::parse(&memory_device(0x8000 | 2048, 0, &strings)).unwrap();
    assert_eq!(
        smbios::memory_module(&in_kib).unwrap()["size_bytes"],
        2097152
    );

    let empty = smbios::Structure::parse(&memory_device(0, 0, &["DIMM B1"])).unwrap();
    assert_eq!(smbios::memory_module(&empty), None);
}

#[test]
fn the_system_is_named_by_its_firmware_without_placeholders_and_says_what_needs_root() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "/sys/class/dmi/id/sys_vendor", "Framework\n");
    write(
        root,
        "/sys/class/dmi/id/product_name",
        "Laptop 13 (AMD Ryzen 7040Series)\n",
    );
    write(
        root,
        "/sys/class/dmi/id/product_version",
        "To Be Filled By O.E.M.\n",
    );
    write(root, "/sys/class/dmi/id/chassis_type", "10\n");
    write(root, "/sys/class/dmi/id/bios_version", "03.05\n");
    write(root, "/sys/class/dmi/id/product_serial", "FRANAA1234\n");
    let serial = root.join("sys/class/dmi/id/product_serial");
    std::fs::set_permissions(&serial, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it regardless, so there's nothing to see when the tests run as root.
    let as_root = std::fs::read(&serial).is_ok();

    let report = read(&bare(root));

    assert_eq!(report["format"], FORMAT);
    assert_eq!(report["system"]["vendor"], "Framework");
    assert_eq!(
        report["system"]["model"],
        "Laptop 13 (AMD Ryzen 7040Series)"
    );
    assert_eq!(report["system"]["version"], Value::Null);
    assert_eq!(report["system"]["chassis"], "laptop");
    assert_eq!(report["firmware"]["version"], "03.05");
    assert_eq!(report["firmware"]["uefi"], false);
    let unread = unread(&report);
    if !as_root {
        assert_eq!(why(&unread, "system.serial"), Some("reading it needs root"));
    }
    let no_entries = "the kernel is built without DMI_SYSFS, which shows the SMBIOS tables";
    assert_eq!(why(&unread, "memory.modules"), Some(no_entries));
    assert_eq!(why(&unread, "firmware.bmc"), Some(no_entries));
}

#[test]
fn a_machine_without_smbios_says_so_once_for_the_system() {
    let root = tempfile::tempdir().unwrap();
    let report = read(&bare(root.path()));
    assert_eq!(report["system"], Value::Null);
    assert_eq!(
        why(&unread(&report), "system"),
        Some("the firmware has no SMBIOS tables")
    );
}

#[test]
fn cpus_are_counted_by_socket_with_their_cores_threads_and_flags() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    // Two sockets, two cores each, two threads per core.
    let mut cpuinfo = String::new();
    for cpu in 0..8u64 {
        let (socket, core) = (cpu / 4, cpu % 2);
        let base = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
        write(
            root,
            &format!("{base}/physical_package_id"),
            format!("{socket}\n"),
        );
        write(root, &format!("{base}/core_id"), format!("{core}\n"));
        let model = if socket == 0 {
            "EPYC 9654"
        } else {
            "EPYC 9655"
        };
        cpuinfo += &format!(
            "processor\t: {cpu}\nvendor_id\t: AuthenticAMD\nmodel name\t: AMD {model}\n\
             flags\t\t: fpu sse avx512f\n\n"
        );
    }
    write(root, "/sys/devices/system/cpu/possible", "0-7\n");
    write(root, "/proc/cpuinfo", cpuinfo);
    write(root, "/sys/devices/system/node/node0/cpulist", "0-3\n");
    write(
        root,
        "/sys/devices/system/node/node0/meminfo",
        "Node 0 MemTotal:  8388608 kB\n",
    );
    write(
        root,
        "/proc/meminfo",
        "MemTotal:       16326412 kB\nMemFree: 1 kB\n",
    );

    let report = read(&bare(root));

    assert_eq!(
        report["cpus"],
        json!([
            { "socket": 0, "vendor": "amd", "model": "AMD EPYC 9654", "cores": 2, "threads": 4,
              "flags": ["fpu", "sse", "avx512f"] },
            { "socket": 1, "vendor": "amd", "model": "AMD EPYC 9655", "cores": 2, "threads": 4,
              "flags": ["fpu", "sse", "avx512f"] },
        ])
    );
    assert_eq!(
        report["numa"],
        json!([{ "node": 0, "cpus": "0-3", "memory_bytes": 8589934592u64 }])
    );
    assert_eq!(report["memory"]["visible_bytes"], 16718245888u64);
    assert_eq!(report["memory"]["installed_bytes"], Value::Null);
}

fn pci_device(root: &Path, address: &str, class: &str, vendor: &str, device: &str) -> PathBuf {
    let path = dir(root, &format!("/sys/devices/pci0000:00/{address}"));
    write(
        root,
        &format!("/sys/devices/pci0000:00/{address}/class"),
        format!("{class}\n"),
    );
    write(
        root,
        &format!("/sys/devices/pci0000:00/{address}/vendor"),
        format!("{vendor}\n"),
    );
    write(
        root,
        &format!("/sys/devices/pci0000:00/{address}/device"),
        format!("{device}\n"),
    );
    link(root, &format!("/sys/bus/pci/devices/{address}"), &path);
    path
}

fn bind(device: &Path, driver: &str) {
    symlink(
        format!("../../../bus/pci/drivers/{driver}"),
        device.join("driver"),
    )
    .unwrap();
}

#[test]
fn gpus_say_their_memory_from_the_driver_or_nvidia_smi_and_why_when_neither_can() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let amd = pci_device(root, "0000:c1:00.0", "0x030000", "0x1002", "0x15bf");
    bind(&amd, "amdgpu");
    wrath_whole::draft::write(amd.join("mem_info_vram_total"), "536870912\n").unwrap();
    let nvidia = pci_device(root, "0000:41:00.0", "0x030200", "0x10de", "0x2330");
    bind(&nvidia, "nvidia");
    pci_device(root, "0000:00:02.0", "0x030000", "0x1234", "0x1111");
    let npu = pci_device(root, "0000:c2:00.1", "0x118000", "0x1022", "0x1502");
    bind(&npu, "amdxdna");
    let accelerator = pci_device(root, "0000:c3:00.0", "0x120000", "0x1022", "0x1502");
    bind(&accelerator, "amdxdna");
    write(
        root,
        "/usr/share/hwdata/pci.ids",
        "# comment\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t15bf  Phoenix1\n\
         \t\t1002 15bf  Phoenix1 subsystem\n10de  NVIDIA Corporation\n\t2330  GH100 [H100]\n\
         1022  Advanced Micro Devices, Inc. [AMD]\n",
    );
    let machine = Machine::at(
        root,
        Box::new(|program, args| {
            assert_eq!(
                (program, args[0]),
                ("nvidia-smi", "--query-gpu=pci.bus_id,memory.total,name")
            );
            Ok("00000000:41:00.0, 81559, NVIDIA H100 80GB HBM3\n".to_owned())
        }),
    );

    let report = read(&machine);

    assert_eq!(
        report["gpus"],
        json!([
            { "pci": "0000:00:02.0", "vendor": "qemu", "name": null, "driver": null,
              "memory_bytes": null },
            { "pci": "0000:41:00.0", "vendor": "nvidia", "name": "NVIDIA H100 80GB HBM3",
              "driver": "nvidia", "memory_bytes": 85520809984u64 },
            { "pci": "0000:c1:00.0", "vendor": "amd", "name": "Phoenix1", "driver": "amdgpu",
              "memory_bytes": 536870912 },
        ])
    );
    assert_eq!(
        report["accelerators"],
        json!([{ "pci": "0000:c3:00.0", "vendor": "amd", "name": null, "driver": "amdxdna" }])
    );
    let device = &report["pci"][2];
    assert_eq!(device["vendor"], "Advanced Micro Devices, Inc. [AMD/ATI]");
    assert_eq!(device["name"], "Phoenix1");
    assert_eq!(report["pci"].as_array().unwrap().len(), 5);
    let unread = unread(&report);
    assert_eq!(
        why(&unread, "gpus.0000:00:02.0.memory_bytes"),
        Some("no driver is bound to it")
    );
    assert_eq!(why(&unread, "gpus.0000:41:00.0.memory_bytes"), None);
}

#[test]
fn an_nvidia_gpu_without_nvidia_smi_says_why_its_memory_is_missing() {
    let root = tempfile::tempdir().unwrap();
    let nvidia = pci_device(root.path(), "0000:41:00.0", "0x030200", "0x10de", "0x2330");
    bind(&nvidia, "nvidia");
    let report = read(&bare(root.path()));
    assert_eq!(
        why(&unread(&report), "gpus.0000:41:00.0.memory_bytes"),
        Some("`nvidia-smi` isn't installed")
    );
}

#[test]
fn disks_say_how_they_are_attached_where_and_how_healthy() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let nvme = dir(
        root,
        "/sys/devices/pci0000:00/0000:c1:00.0/nvme/nvme0/nvme0n1",
    );
    link(root, "/sys/block/nvme0n1", &nvme);
    symlink("../../nvme0", nvme.join("device")).unwrap();
    write(root, "/sys/block/nvme0n1/size", "7814037168\n");
    write(root, "/sys/block/nvme0n1/dev", "259:0\n");
    write(root, "/sys/block/nvme0n1/queue/rotational", "0\n");
    write(
        root,
        "/run/udev/data/b259:0",
        "S:disk/by-path/x\nE:ID_SERIAL_SHORT=2526510F3F40\nE:ID_MODEL=CT4000T500SSD3\n\
         E:ID_REVISION=P8CR013\nE:ID_PATH=pci-0000:c1:00.0-nvme-1\n",
    );
    let sata = dir(
        root,
        "/sys/devices/pci0000:00/0000:00:17.0/ata1/host0/target0:0:0/0:0:0:0/block/sda",
    );
    link(root, "/sys/block/sda", &sata);
    std::fs::create_dir(sata.join("device")).unwrap();
    write(root, "/sys/block/sda/size", "3907029168\n");
    write(root, "/sys/block/sda/queue/rotational", "1\n");
    write(root, "/sys/block/sda/device/model", "ST2000DM008\n");
    let vda = dir(
        root,
        "/sys/devices/pci0000:00/0000:00:04.0/virtio2/block/vda",
    );
    link(root, "/sys/block/vda", &vda);
    std::fs::create_dir(vda.join("device")).unwrap();
    write(root, "/sys/block/vda/size", "41943040\n");
    write(root, "/sys/block/vda/serial", "wrath-root\n");
    dir(root, "/sys/devices/virtual/block/loop0");
    write(root, "/sys/block/loop0/size", "100\n");
    let empty = dir(
        root,
        "/sys/devices/pci0000:00/0000:00:14.0/usb1/1-1/block/sdb",
    );
    link(root, "/sys/block/sdb", &empty);
    std::fs::create_dir(empty.join("device")).unwrap();
    write(root, "/sys/block/sdb/size", "0\n");
    let machine = Machine::at(
        root,
        Box::new(|program, args| match (program, args.last().copied()) {
            ("smartctl", Some("/dev/nvme0n1")) => Ok(r#"{
                "smart_status": {"passed": true}, "temperature": {"current": 41},
                "power_on_time": {"hours": 1200},
                "nvme_smart_health_information_log": {"percentage_used": 3}
            }"#
            .to_owned()),
            ("smartctl", Some("/dev/sda")) => Ok(r#"{
                "smartctl": {"messages": [{"string": "Permission denied"}]}
            }"#
            .to_owned()),
            _ => panic!("ran {program} {args:?}"),
        }),
    );

    let report = read(&machine);

    assert_eq!(
        report["disks"],
        json!([
            { "name": "nvme0n1", "kind": "nvme", "media": "ssd", "size_bytes": 4000787030016u64,
              "model": "CT4000T500SSD3", "serial": "2526510F3F40", "firmware": "P8CR013",
              "wwn": null, "path": "pci-0000:c1:00.0-nvme-1", "removable": false,
              "health": { "passed": true, "temperature_c": 41, "power_on_hours": 1200,
                          "used_percent": 3 } },
            { "name": "sda", "kind": "sata", "media": "hdd", "size_bytes": 2000398934016u64,
              "model": "ST2000DM008", "serial": null, "firmware": null, "wwn": null,
              "path": null, "removable": false, "health": null },
            { "name": "vda", "kind": "virtio", "media": "ssd", "size_bytes": 21474836480u64,
              "model": null, "serial": "wrath-root", "firmware": null, "wwn": null,
              "path": null, "removable": false, "health": null },
        ])
    );
    let unread = unread(&report);
    assert_eq!(why(&unread, "disks.sda.health"), Some("Permission denied"));
    assert_eq!(
        why(&unread, "disks.vda.health"),
        Some("virtio disks don't report their health")
    );
}

#[test]
fn interfaces_with_hardware_behind_them_say_their_driver_link_and_slot() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let card = dir(root, "/sys/devices/pci0000:40/0000:41:00.0");
    symlink("../../../bus/pci/drivers/ice", card.join("driver")).unwrap();
    write(
        root,
        "/sys/devices/pci0000:40/0000:41:00.0/sriov_totalvfs",
        "64\n",
    );
    write(
        root,
        "/sys/devices/pci0000:40/0000:41:00.0/sriov_numvfs",
        "8\n",
    );
    link(root, "/sys/class/net/enp65s0f0/device", &card);
    for (file, text) in [
        ("type", "1"),
        ("address", "b4:96:91:00:00:01"),
        ("mtu", "9000"),
        ("carrier", "1"),
        ("speed", "25000"),
        ("ifindex", "2"),
    ] {
        write(
            root,
            &format!("/sys/class/net/enp65s0f0/{file}"),
            format!("{text}\n"),
        );
    }
    write(root, "/run/udev/data/n2", "E:ID_PATH=pci-0000:41:00.0\n");
    let wifi = dir(root, "/sys/devices/pci0000:00/0000:01:00.0");
    link(root, "/sys/class/net/wlan0/device", &wifi);
    dir(root, "/sys/class/net/wlan0/wireless");
    write(root, "/sys/class/net/wlan0/type", "1\n");
    write(root, "/sys/class/net/wlan0/speed", "-1\n");
    dir(root, "/sys/class/net/br0");
    dir(root, "/sys/class/net/lo");
    let machine = Machine::at(
        root,
        Box::new(|program, args| {
            assert_eq!(
                (program, args),
                ("networkctl", &["lldp", "--json=short"][..])
            );
            Ok(
                r#"{"Neighbors": [{"InterfaceIndex": 2, "InterfaceName": "enp65s0f0",
                "Neighbors": [{"ChassisID": "00:1c:73:aa:bb:cc", "PortID": "Ethernet12",
                "PortDescription": "rack 4 u20", "SystemName": "tor-4a", "VlanID": 100}]}]}"#
                    .to_owned(),
            )
        }),
    );

    let report = read(&machine);

    assert_eq!(
        report["interfaces"],
        json!([
            { "name": "enp65s0f0", "kind": "ethernet", "driver": "ice",
              "address": "b4:96:91:00:00:01", "mtu": 9000, "link": true, "speed_mbps": 25000,
              "pci": "0000:41:00.0", "path": "pci-0000:41:00.0",
              "sriov": { "total": 64, "enabled": 8 },
              "lldp": [{ "chassis": "00:1c:73:aa:bb:cc", "port": "Ethernet12",
                         "port_description": "rack 4 u20", "system": "tor-4a",
                         "system_description": null, "vlan": 100 }] },
            { "name": "wlan0", "kind": "wifi", "driver": null, "address": null, "mtu": null,
              "link": false, "speed_mbps": null, "pci": "0000:01:00.0", "path": null,
              "sriov": null, "lldp": [] },
        ])
    );
    assert_eq!(why(&unread(&report), "interfaces.lldp"), None);

    let report = read(&bare(root));
    assert_eq!(report["interfaces"][0]["lldp"], Value::Null);
    assert_eq!(
        why(&unread(&report), "interfaces.lldp"),
        Some("`networkctl` isn't installed")
    );
}

#[test]
fn the_tpm_secure_boot_iommu_and_usb_devices_are_read() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "/sys/class/tpm/tpm0/tpm_version_major", "2\n");
    let efivars = "/sys/firmware/efi/efivars";
    write(
        root,
        &format!("{efivars}/SecureBoot-{EFI_GLOBAL}"),
        [6, 0, 0, 0, 1],
    );
    write(
        root,
        &format!("{efivars}/SetupMode-{EFI_GLOBAL}"),
        [6, 0, 0, 0, 0],
    );
    dir(root, "/sys/class/iommu/ivhd0");
    dir(root, "/sys/kernel/iommu_groups/0");
    dir(root, "/sys/kernel/iommu_groups/1");
    for (port, vendor, product) in [("1-2", "32ac", "Laptop Module"), ("usb1", "1d6b", "hub")] {
        write(
            root,
            &format!("/sys/bus/usb/devices/{port}/idVendor"),
            format!("{vendor}\n"),
        );
        write(
            root,
            &format!("/sys/bus/usb/devices/{port}/product"),
            format!("{product}\n"),
        );
    }
    write(root, "/sys/bus/usb/devices/1-2/idProduct", "0014\n");
    write(root, "/sys/bus/usb/devices/1-2/speed", "480\n");
    dir(root, "/sys/bus/usb/devices/1-2:1.0");

    let report = read(&bare(root));

    assert_eq!(
        report["security"],
        json!({
            "tpm": { "version": "2.0" }, "secure_boot": true, "setup_mode": false,
            "iommu": { "enabled": true, "groups": 2 },
        })
    );
    assert_eq!(report["firmware"]["uefi"], true);
    assert_eq!(
        report["usb"],
        json!([{ "port": "1-2", "vendor_id": "32ac", "product_id": "0014",
                 "manufacturer": null, "product": "Laptop Module", "speed_mbps": 480 }])
    );
}

#[test]
fn names_sort_with_their_numbers() {
    let root = tempfile::tempdir().unwrap();
    for cpu in ["cpu10", "cpu2", "cpu1", "cpufreq"] {
        dir(root.path(), &format!("/x/{cpu}"));
    }
    assert_eq!(
        bare(root.path()).names("/x"),
        ["cpu1", "cpu2", "cpu10", "cpufreq"]
    );
}
