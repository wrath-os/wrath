# 0073: Booting over the network: one initrd with everything in it

Status: proposed, 2026-12-23.

## Context

0070 has blank machines join starmole with an invite the network boot hands them, and says the
network-boot service stays outside wrath. But nothing wrath built could boot from a network: an
image's root is a partition the initrd finds by its label. The scenarios booted the installer from
a disk and passed the invite as a network boot would.

## Decision

`wrath build --netboot` makes a directory with three files:

- `kernel`, the system's own.
- `initrd`, the system's own initrd followed by an archive with the whole root in it, a compressed
  read-only erofs file, and the unit that mounts it. An overlay in memory takes what's written.
- `boot.ipxe`, which starts the two with the system's kernel options and then `${options}`, for the
  script that chains to it to set, such as `starmole.invite=...`.

Any system can boot this way, but it's for the installer. With no firmware the tutorial's is
450 MB, and `linux-firmware` adds 1 GB.

Two more things were missing for an install with nobody at the machine:

- `wrath install --host NAME --reboot` reboots it into what was installed. The installer's agent has
  to allow `reboot`.
- `wrath machines accept` makes the machine's hardware profile and keeps it in `hardware/NAME.toml`,
  named in its entry. Install made one too, but only in the copy it sent to the machine, so the next
  `apply --host` built without it. `--hardware` still names one that several machines share.

Serving it stays outside wrath, as 0070 has it. grapes has iPXE, dnsmasq and caddy for it, and the
tutorial `docs/netboot-cluster.md` shows a configuration. The scenario `netboot-cluster` follows the
tutorial with VMs whose firmware boots from the network.

## Rejected

- An initrd that fetches the root over HTTP. It would need less memory while it starts, but the
  initrd would need the network, drivers and firmware for it, and an address to fetch from, where
  the firmware and iPXE have all that working already.
- One UKI for the firmware's own HTTP boot. It has nowhere to put an invite, which each fleet has
  its own of, and not all firmware has HTTP boot. It could come with Secure Boot: iPXE has
  a signed build, but that only starts a kernel signed with a key the machine already trusts.
- A `services.netboot` module. The desk that serves it needn't run wrath, and it's two programs and
  one short file.

## Not settled

- The installer holds the system it's sent in memory before it's on the disk, so a machine needs
  memory for both. A Kubernetes node with 4 GB installs. Writing it straight to the disk would need
  less.
