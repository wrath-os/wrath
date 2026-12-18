//! Network interfaces backed by hardware.

use serde_json::{Value, json};

use crate::{Machine, Unread, link_name, number, udev};

const NET: &str = "/sys/class/net";

/// Every interface with a device behind it, with the neighbours LLDP told of. Bridges, bonds,
/// tunnels and other virtual ones are left out.
pub fn interfaces(machine: &Machine, unread: &mut Unread) -> Vec<Value> {
    let names: Vec<String> = machine
        .names(NET)
        .into_iter()
        .filter(|name| machine.path(&format!("{NET}/{name}/device")).exists())
        .collect();
    if names.is_empty() {
        return Vec::new();
    }
    let neighbours = match machine.run("networkctl", &["lldp", "--json=short"]) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map_err(|_| "networkctl printed something other than JSON".to_owned()),
        Err(why) => Err(why),
    };
    let neighbours = neighbours
        .map_err(|why| unread.add("interfaces.lldp", why))
        .ok();
    names
        .iter()
        .map(|name| {
            let mut interface = interface(machine, name);
            interface["lldp"] = match &neighbours {
                Some(neighbours) => Value::Array(lldp(neighbours, name)),
                None => Value::Null,
            };
            interface
        })
        .collect()
}

/// What `networkctl lldp` heard on the interface `name`: each neighbour's chassis and port, and
/// the name and description it gave.
fn lldp(neighbours: &Value, name: &str) -> Vec<Value> {
    let heard = neighbours["Neighbors"].as_array().into_iter().flatten();
    heard
        .filter(|interface| interface["InterfaceName"] == name)
        .flat_map(|interface| interface["Neighbors"].as_array().into_iter().flatten())
        .map(|neighbour| {
            json!({
                "chassis": neighbour["ChassisID"],
                "port": neighbour["PortID"],
                "port_description": neighbour["PortDescription"],
                "system": neighbour["SystemName"],
                "system_description": neighbour["SystemDescription"],
                "vlan": neighbour["VlanID"],
            })
        })
        .collect()
}

fn interface(machine: &Machine, name: &str) -> Value {
    let dir = format!("{NET}/{name}");
    let text = |file: &str| machine.text(&format!("{dir}/{file}"));
    let device = machine.path(&format!("{dir}/device"));
    let wireless = machine.path(&format!("{dir}/wireless")).exists()
        || machine.path(&format!("{dir}/phy80211")).exists();
    let kind = match text("type").as_deref() {
        _ if wireless => "wifi",
        Some("1") => "ethernet",
        Some("32") => "infiniband",
        _ => "other",
    };
    let props = text("ifindex")
        .map(|index| udev(machine, &format!("n{index}")))
        .unwrap_or_default();
    // A PCI device's name is its address, such as 0000:41:00.0.
    let pci = std::fs::canonicalize(&device).ok().and_then(|path| {
        let name = path.file_name()?.to_str()?.to_owned();
        (path.display().to_string().contains("/pci") && name.contains(':')).then_some(name)
    });
    let sriov = number(text("device/sriov_totalvfs")).map(|total| {
        json!({ "total": total, "enabled": number(text("device/sriov_numvfs")).unwrap_or(0) })
    });
    // Reading speed fails while the link is down, and some drivers say -1.
    let speed = text("speed")
        .and_then(|speed| speed.parse::<i64>().ok())
        .filter(|&s| s > 0);
    json!({
        "name": name,
        "kind": kind,
        "driver": link_name(&device.join("driver")),
        "address": text("address"),
        "mtu": number(text("mtu")),
        "link": text("carrier").as_deref() == Some("1"),
        "speed_mbps": speed,
        "pci": pci,
        "path": props.get("ID_PATH"),
        "sriov": sriov,
    })
}
