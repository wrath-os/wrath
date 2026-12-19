//! What each network interface loses going from one model to another: a machine reached over
//! one is cut off when its configuration, an address or DHCP goes.

use std::collections::{BTreeMap, BTreeSet};

use crate::File;

const NETWORKS: &str = "/etc/systemd/network/";

/// How the files in `/etc/systemd/network` configure an interface, as far as reaching it goes.
#[derive(Debug, Default, PartialEq, Eq)]
struct Configured {
    addresses: BTreeSet<String>,
    dhcp: bool,
}

/// What `before` configured for an interface that `after` doesn't, a warning each.
pub fn cut_off(before: &BTreeMap<String, File>, after: &BTreeMap<String, File>) -> Vec<String> {
    let (was, is) = (interfaces(before), interfaces(after));
    let mut warnings = Vec::new();
    for (name, was) in &was {
        let lost = match is.get(name) {
            None => "loses its network configuration".to_owned(),
            Some(is) => {
                let mut lost: Vec<String> = was
                    .addresses
                    .difference(&is.addresses)
                    .map(|address| format!("loses {address}"))
                    .collect();
                if was.dhcp && !is.dhcp {
                    lost.push("stops asking for an address by DHCP".to_owned());
                }
                if lost.is_empty() {
                    continue;
                }
                lost.join(" and ")
            }
        };
        warnings.push(format!(
            "{name} {lost}. If this machine is reached over {name}, `wrath try` switches back by \
             itself once it's cut off."
        ));
    }
    warnings
}

/// Each interface the `.network` files match by name, and how they configure it.
fn interfaces(files: &BTreeMap<String, File>) -> BTreeMap<String, Configured> {
    let mut found: BTreeMap<String, Configured> = BTreeMap::new();
    let networks = files
        .iter()
        .filter(|(path, _)| path.starts_with(NETWORKS) && path.ends_with(".network"));
    for (_, file) in networks {
        let mut names = Vec::new();
        let mut configured = Configured::default();
        let mut section = "";
        for line in file.text.lines().map(str::trim) {
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name;
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match (section, key.trim()) {
                ("Match", "Name") => names.extend(value.split_whitespace().map(str::to_owned)),
                ("Network" | "Address", "Address") if !value.is_empty() => {
                    configured.addresses.insert(value.to_owned());
                }
                ("Network", "DHCP") => {
                    configured.dhcp = matches!(value, "yes" | "true" | "ipv4" | "ipv6");
                }
                _ => {}
            }
        }
        for name in names {
            let entry = found.entry(name).or_default();
            entry.addresses.extend(configured.addresses.iter().cloned());
            entry.dhcp |= configured.dhcp;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(list: &[(&str, &str)]) -> BTreeMap<String, File> {
        list.iter()
            .map(|(path, text)| {
                let file = File {
                    mode: 0o644,
                    text: (*text).to_owned(),
                };
                (format!("{NETWORKS}{path}"), file)
            })
            .collect()
    }

    const NAT: &str = "[Match]\nName=eth0\n\n[Network]\nDHCP=yes\n";
    const CLUSTER: &str = "[Match]\nName=eth1\n\n[Network]\nAddress=192.168.100.14/24\n";

    #[test]
    fn an_interface_that_loses_its_configuration_is_warned_of() {
        let before = files(&[("50-nat.network", NAT), ("50-cluster.network", CLUSTER)]);
        let after = files(&[("50-cluster.network", CLUSTER)]);
        assert_eq!(
            cut_off(&before, &after),
            [
                "eth0 loses its network configuration. If this machine is reached over eth0, \
              `wrath try` switches back by itself once it's cut off."
            ]
        );
        assert!(cut_off(&after, &before).is_empty());
    }

    #[test]
    fn an_address_or_dhcp_that_goes_is_warned_of_and_what_moves_files_isnt() {
        let before = files(&[("50-cluster.network", CLUSTER)]);
        let moved = files(&[("10-eth1.network", CLUSTER)]);
        assert!(cut_off(&before, &moved).is_empty());

        let other = "[Match]\nName=eth1\n\n[Address]\nAddress=192.168.100.20/24\n";
        let warnings = cut_off(&before, &files(&[("50-cluster.network", other)]));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("eth1 loses 192.168.100.14/24."));

        let static_only = "[Match]\nName=eth0\n\n[Network]\nDHCP=no\nAddress=10.0.2.15/24\n";
        let warnings = cut_off(
            &files(&[("50-nat.network", NAT)]),
            &files(&[("50-nat.network", static_only)]),
        );
        assert!(warnings[0].starts_with("eth0 stops asking for an address by DHCP."));
        assert!(cut_off(&BTreeMap::new(), &before).is_empty());
    }
}
