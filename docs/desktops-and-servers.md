# Desktops and servers

[Setting up a machine](setting-up.md) is about how a configuration works. This page goes through
what most machines need, a part at a time: hardware, language, the network, a desktop, backups,
containers and services. Each part is a few options, and `wrath options NAME` lists the rest, such
as `wrath options networking`.

## Hardware

Most laptops need firmware for their wifi and graphics, and every machine is better off with its
CPU's microcode updates:

```toml
[hardware]
firmware = ["linux-firmware"]
microcode = "amd"                     # or "intel"
```

The kernel is `linux` unless you pick another, such as `kernel.package = "linux-latest"` for
the newest release. `kernel.modules` loads modules at every boot, `kernel.module_options` passes
them options, and `kernel.sysctl` sets the kernel's settings:

```toml
[kernel]
modules = ["nbd"]
module_options.nbd = "nbds_max=2"
sysctl."vm.swappiness" = 10
```

`wrath status --inventory` shows what the machine can tell about itself: the system and its
firmware, CPUs, memory down to the modules, GPUs, disks with their health, interfaces, the TPM
and Secure Boot. Anything it couldn't read is listed at the end, with the reason. Serial numbers
and memory modules need root, and disk health needs `smartmontools` in your packages.

```console
$ wrath status --inventory
system     Framework Desktop (AMD Ryzen AI Max 300 Series), mini, firmware 03.05 (UEFI)
cpu        AMD RYZEN AI MAX+ 395 w/ Radeon 8060S, 16 cores, 32 threads
memory     125 GB usable
disk       nvme0n1: nvme ssd 4.0 TB, CT4000T500SSD3, pci-0000:c1:00.0-nvme-1
interface  wlan0: wifi, mt7925e, 02:00:00:00:00:01, up, pci-0000:c0:00.0
security   TPM 2.0, Secure Boot off, IOMMU on
devices    41 PCI, 7 USB; `--json` lists them
```

With `--json` it's the whole report, the same one the installer gives and another machine gets
through the agent. The format is versioned, and newer versions only add to it.

A server's ports also say which switch and port they're plugged into, from what the switch
announces with LLDP. `networking.lldp` keeps announcements from other machines too, and can
announce this one:

```toml
[networking]
lldp = { listen = "all", announce = true }
```

### Hardware profiles

What a machine is can be kept apart from what it does, in a hardware profile: a file in
`hardware/` that sets the `hardware`, `kernel` and `boot` options a kind of machine needs, and says
in `[matches]` which machines it fits. A machine names its profile with `hardware` under
`[machine]` in `system.toml`, or in its entry in `machines.toml` when the configuration has roles.
grapes has profiles for kinds of parts, named like `grapes:amd-cpu` or `grapes:nvidia-gpu`, which
a profile can include.

```toml
# hardware/gpu-server.toml
[matches]
system = { vendor = "Supermicro" }
gpus = { vendor = "nvidia", count = { at_least = 2 } }
memory.visible_bytes = { at_least = "256G" }

[hardware]
nvidia.enable = true
microcode = "amd"
```

```toml
# machines.toml
gpu-01 = { role = "worker", hardware = "gpu-server" }
```

A condition is on a field of the inventory: a value, `within` a list of them, or `at_least` an
amount, with sizes such as `"80G"`. A list such as `gpus` or `disks` fits when one of its items
fits what's said about it, or `count` of them. Only what says what the hardware is can be
matched, not a disk's health or whether a link is up. A profile can include another, and
setting anything other than hardware options in one is an error.

`apply` and `try` refuse a system built for a profile the machine doesn't fit, and say which
condition it misses and where it's written; `--ignore-hardware` switches anyway. `plan` says
whether it fits, and `--hardware NAME` builds or plans for another profile, as `--role` does for
another role.

A configuration that names no hardware gets a profile at install, made from what the machine has:
it includes each of grapes' profiles the machine fits, and matches the machine's make, model and
CPU make. Install writes it to `hardware/this-machine.toml` (or the machine's name) in the copy it
installs, and says to add it to the configuration's repository. `wrath status --inventory
--profile` prints the same profile for a machine that's already running.

```toml
# hardware/this-machine.toml
include = [
  { path = "hardware/amd-cpu.toml", source = "grapes" },
  { path = "hardware/amd-gpu.toml", source = "grapes" },
  { path = "hardware/wifi.toml", source = "grapes" },
]

[matches]
system = { vendor = "Framework", model = "Laptop 13 (AMD Ryzen 7040Series)" }
cpus = { vendor = "amd" }
```

## Time, language and keyboard

```toml
[system]
hostname = "framework"
timezone = "Europe/Stockholm"
locale = "en_US.UTF-8"
formats = "sv_SE.UTF-8"               # Swedish dates, numbers and paper, in English
keymap = "sv-latin1"                  # on the console; a desktop has its own
```

The clock is set from time servers over the network. Without `time.servers`, it uses those the
network hands out, and then the public NTP pool.

## The network

Every wired interface gets an address over DHCP, and systemd-resolved answers DNS, with nothing
in the configuration. A machine with a fixed address lists its networks instead, and then only
those are configured:

```toml
[networking.networks.lan]
match = ["enp1s0"]                    # globs like `enp*` work too
dhcp = "no"
addresses = ["192.0.2.10/24", "2001:db8::10/64"]
routes = [{ via = "192.0.2.1" }]      # the default route, since it has no `to`

[networking.dns]
fallback = ["9.9.9.9"]
dns_over_tls = "opportunistic"
```

Bonds, VLANs, bridges and VRFs are devices under `networking.devices`, and `networking.links`
picks out ports by MAC address, driver or PCI path for a server with many of them.

Wifi is iwd, along with the firmware above:

```toml
[networking.wireless]
enable = true
country = "SE"
```

Join a network with `iwctl station wlan0 connect "My Network"`. iwd remembers it from then on.

For getting in from elsewhere, SSH logs in with keys only, unless `password_authentication` says
otherwise, and opens its port in the firewall:

```toml
[services.ssh]
enable = true

[users.john]
authorized_keys = ["ssh-ed25519 AAAA... john@laptop"]

[services.tailscale]
enable = true
trust_interface = true                # let the tailnet past the firewall
```

Tailscale's login is the machine's own, kept outside the configuration: run `sudo tailscale up`
once.

## A desktop

A desktop is a session, the shell around it, and the things a person at the machine expects:

```toml
[desktop]
session = "niri"
shell = "noctalia"                    # its bar, launcher, notifications and lock screen
autologin = "john"                    # leave it out to be asked who logs in

[audio]
enable = true

[bluetooth]
enable = true
```

greetd starts the session on the first console, asking who logs in unless `autologin` names
someone. Graphics drivers come with the session. Audio is PipeWire, and with Bluetooth on it
plays to Bluetooth headphones too; pair them with `bluetoothctl`.

Fonts are picked by what programs ask for, `sans-serif`, `serif`, `monospace` or `emoji`. The
defaults are Inter, DejaVu Serif, JetBrainsMono Nerd Font and Noto Color Emoji, and another
goes in with its package:

```toml
packages = ["nerd-fonts-iosevka"]

[fonts]
monospace = "Iosevka Nerd Font"
```

How it looks and what keys do, per user, is under
[Look and keys](setting-up.md#look-and-keys), and niri's and noctalia's own settings under
[Programs' settings](setting-up.md#programs-settings).

## Backups

restic copies paths to a repository on a timer, hourly by default, encrypted with a password kept
as a secret:

```toml
[services.restic.backups.home]
repository = "s3:https://hel1.your-objectstorage.com/backups"
paths = ["/home"]
exclude = ["node_modules", "*/target"]
password = { secret = "restic-password" }
environment = { secret = "restic-bucket" }   # AWS_ACCESS_KEY_ID=... lines
when = "daily"

[secrets.restic-password]
[secrets.restic-bucket]
```

`wrath secret edit restic-password` fills in a secret, and `sudo wrath backup now` runs every
backup and waits for them, or `wrath backup now home` just the one. The first backup makes the
repository when there isn't one yet.

## Containers

```toml
[programs.podman]
enable = true
```

Root and every user can run containers with podman, rootless for users. `podman run alpine` looks
for `alpine` on Docker Hub, and `search_registries` lists others to look in.

For containers spread over several machines, they can form a [Kubernetes](kubernetes.md) cluster.

## Services

A few services come up often enough to have a module:

```toml
# A web server, with a site from a directory and one passed on to a program.
[services.nginx.main]
enable = true
open_firewall = true

[services.nginx.main.sites.blog]
domains = ["blog.example.com"]
root = "/srv/blog"

[services.nginx.main.sites.app]
domains = ["app.example.com"]
proxy = "http://127.0.0.1:3000"

# Folders kept in step with other machines.
[services.syncthing.main.devices.laptop]
id = "MFZWI3D-BONSGYC-YLTMRWG-C43ENR5-QXGZDMM-FZWI3DP-BONSGYY-LTMRWAD"

[services.syncthing.main.folders.notes]
path = "/var/lib/syncthing/notes"
devices = ["laptop"]
```

For anything without a module, write its systemd unit yourself, as in
[Services](setting-up.md#services).

## Putting it together

A laptop:

```toml
include = ["disks.toml"]              # see Disks and encryption

[system]
hostname = "laptop"
timezone = "Europe/Stockholm"
locale = "en_US.UTF-8"

[hardware]
firmware = ["linux-firmware"]
microcode = "intel"

[networking.wireless]
enable = true
country = "SE"

[desktop]
session = "niri"
shell = "noctalia"

[audio]
enable = true

[bluetooth]
enable = true

[zram]
enable = true

[users.john]
extra_groups = ["wheel", "video"]
shell = "zsh"
packages = ["helix", "jujutsu"]
```

A server that follows its configuration from a repository and checks it's doing its job after
each upgrade:

```toml
include = ["disks.toml"]

[system]
hostname = "web-1"

[updates]
from = "github:you/machines//web-1"
automatic = "daily"

[boot.health]
gateway = true
http = ["http://localhost/health"]

[services.ssh]
enable = true
boot_health = true

[services.nginx.main]
enable = true
open_firewall = true

[services.nginx.main.sites.app]
domains = ["app.example.com"]
proxy = "http://127.0.0.1:3000"

[users.ops]
extra_groups = ["wheel"]
authorized_keys = ["ssh-ed25519 AAAA... ops@laptop"]
```

[Disks and encryption](disks.md) has layouts for both.
