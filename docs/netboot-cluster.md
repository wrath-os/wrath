# A cluster over the network

Blank machines become a Kubernetes cluster without a USB stick, a screen or a keyboard on any
of them. You turn them on, they boot an installer over the network and turn up in a list on your own
machine, and you do the rest from there. Nothing runs SSH.

It works like this:

1. The machine's firmware asks the network for something to boot, and gets wrath's installer. That
   runs from memory and touches no disk.
2. The installer joins your [starmole](https://github.com/starmole-dev/starmole) network, a private
   one where every machine is known by its key. There it's called `pending-` and a number, and
   waits. It lets you look at the machine and install it, and nobody else.
3. You give it a name and a role, install it, and it reboots into its own system.
4. One command makes a cluster of the machines.

If you have a stick and can walk up to the machines, [Your first cluster](first-cluster.md) is
easier. This one pays off when there are more machines, or when they're somewhere else. The files
are also in
[`examples/netboot-cluster`](https://github.com/wrath-os/wrath/tree/main/examples/netboot-cluster),
and a test turns on blank machines and does what this page says, in VMs so far, so if something here
doesn't work on yours, please [tell us](https://github.com/wrath-os/wrath/issues).

## What you need

Any number of machines, of any kind, VMs among them. They don't have to be alike. The page has three
and calls them n1, n2 and n3. [How many machines, and
which](first-cluster.md#how-many-machines-and-which) says what to do with fewer or more.

- x86_64 machines with UEFI, a TPM 2.0, 4 GB of memory or more and a disk each **that can be
  erased**. In their firmware, turn on network boot (often "PXE" or "network stack") and turn off
  Secure Boot, which refuses the iPXE and the installer built here.
- A wired network they and your own machine are on, with DHCP. This page has them in `10.0.0.0/24`.
  Give each machine a fixed address in your router, by its MAC address, since the nodes of a cluster
  know each other by address.
- A Linux machine that stays on while you do this, called the desk here, at `10.0.0.5`. It needs
  wrath (see [Getting started](getting-started.md)) on its `PATH`, erofs-utils, `kubectl`, an SSH
  key, `dnsmasq` from your distribution, and
  [starmole](https://github.com/starmole-dev/starmole#install) 0.4.0 or later.

Anyone on that network can answer a machine's network boot, or read what yours is sent. Do this on a
network you trust.

## Make the starmole network

starmole connects machines by their keys and decides who may do what. It's what lets a
blank machine find you, and lets in you and nobody else, with no address to look up or password to
set. If you have a network already,
use it, and skip to the ids below. Otherwise make one on the desk:

```sh
starmole init
starmole net init
```

`net init` prints the network's id. Put it in `~/.config/starmole/config.toml`:

```toml
[network]
id = "8a408a64..."
```

Then start starmole and make the desk an admin that may invite others. `systemctl --user enable
--now starmole` does the first with the unit from starmole's release, or run `starmole daemon` in a
terminal of its own:

```sh
starmole net sign --name desk --tags admin --groups admins | starmole cert install -
starmole net sign-issuer --any | starmole cert install -
starmole reload
```

You need two ids in a moment: the network's, and the desk's own, which `starmole id` prints.

## Describe the machines

Make a directory for the configuration, preferably a repository. Run the commands on the rest of
this page in it:

```text
lab/
├── common.toml
├── roles/node.toml
├── installer/system.toml
└── dnsmasq.conf
```

`common.toml` has what any machine of yours would: an encrypted disk that the TPM unlocks, an
address by DHCP, and starmole. `id` is the network's id and `issuer` the desk's. The last lines let
you do anything to the machine from the desk:

```toml
# common.toml
# What every machine has.
[disks.main]
partitions.esp = { size = "1G", format = "vfat", mount = "/boot" }
partitions.system = { size = "rest", encrypt = true }

[filesystems.root]
on = ["main.system"]
subvolumes."@root" = { mount = "/" }
subvolumes."@wrath" = { mount = "/wrath" }

[unlock]
tpm2 = true

[networking]
dhcp = true

[services.starmole]
enable = true
network = { id = "8a408a64...", issuer = "b0329429..." }

[agent]
allow = [{ from = "group:admins", verbs = ["*"] }]
```

`roles/node.toml` is a machine of the cluster. All three are control planes here, the nodes
that run the cluster itself, and `workloads` has them run your apps too:

```toml
# roles/node.toml
# A machine of the cluster: a control plane that runs your pods too.
include = ["common.toml"]

[services.kubernetes]
enable = true
version = "1.37"
control_plane = true
workloads = true
node_networks = ["10.0.0.0/24"]
```

There's no list of machines yet. You'll add each one as it turns up.

A few files on the way are secret or thrown away after, and install copies the whole directory to
the machine. So keep those somewhere else:

```sh
mkdir -m 700 ~/lab-private
```

## Make the installer

It's a small system of its own, with the same two ids. It lets admins look at the machine, install
it and reboot it:

```toml
# installer/system.toml
# What a blank machine boots from the network. It joins starmole and waits to be installed.
packages = ["cryptsetup", "btrfs-progs", "dosfstools"]

[system]
hostname = "installer"

[networking]
dhcp = true

[services.starmole]
enable = true
network = { id = "8a408a64...", issuer = "b0329429..." }

[agent]
allow = [{ from = "group:admins", verbs = ["facts", "install", "reboot"] }]
```

It has no firmware for devices, which keeps it at about 450 MB. Most wired network cards work
without. If yours doesn't, add `hardware.firmware = ["linux-firmware"]`, which makes it 1 GB
larger, and the machine then needs that much more memory.

Pin what everything is built from, and build it:

```sh
sudo install -d -o "$USER" /srv/netboot
wrath -C installer check
wrath -C installer update wrath
wrath -C installer build --netboot -o /srv/netboot/installer
wrath -C . check
wrath -C . update wrath
```

`/srv/netboot/installer` now has a kernel, an initrd with the whole installer in it, and
`boot.ipxe`, which starts them. The next one you build goes in the same place.

## Serve it

Firmware can fetch a small program but not much more, so it gets [iPXE](https://ipxe.org), which
fetches the rest over HTTP:

```sh
wrath -C installer build ipxe -o ~/lab-private/ipxe
cp ~/lab-private/ipxe/share/ipxe/snponly.efi /srv/netboot/
```

iPXE looks for a script called `autoexec.ipxe` next to itself. Yours says where the installer is and
hands it an invite to your starmole network. The invite works for as many machines as `--uses` says,
for one day, and all it gives them is a place in the list of pending ones:

```sh
starmole invite --uses 3 --prefix pending --tags pending --renew-until 7d --expires 1d \
  > ~/lab-private/pending
cat > /srv/netboot/autoexec.ipxe <<END
#!ipxe
dhcp
set options starmole.invite=$(cat ~/lab-private/pending)
chain http://10.0.0.5:8080/installer/boot.ipxe
END
```

Anyone on the network can read that script. With the invite they could add a machine to the list of
pending ones, or use it up, but not reach anything.

`dnsmasq.conf` tells machines where to find iPXE. Your router goes on handing out the addresses:

```ini
# dnsmasq.conf
# Tells machines that boot from the network where to find iPXE. The network's own DHCP server goes
# on giving out the addresses.
port=0
dhcp-range=10.0.0.0,proxy
dhcp-leasefile=/run/netboot.leases
pxe-service=X86-64_EFI,"wrath installer",snponly.efi
enable-tftp
tftp-root=/srv/netboot
log-dhcp
```

Run it and a web server, each in a terminal of its own:

```sh
sudo dnsmasq --no-daemon --conf-file=dnsmasq.conf
wrath -C installer run caddy -- file-server --root /srv/netboot --listen :8080
```

If the desk has a firewall, open UDP ports 67, 69 and 4011 and TCP port 8080 for this.

## Turn them on

A machine with an empty disk goes on to the network by itself. One with something on its disk needs
to be told once, usually with F12 as it starts, or from its management controller. dnsmasq prints
each machine it answers, and a minute or so later you should see them all:

```console
$ wrath -C . machines pending
pending-3f9a12bc04  seen 12s ago  Dell Inc. PowerEdge R650 serial 7XK2 uuid 4c4c4544-0042-...
pending-9d0e41ab27  seen 9s ago  Dell Inc. PowerEdge R650 serial 7XK3 uuid 4c4c4544-0043-...
pending-51c7f0e8aa  seen 9s ago  Dell Inc. PowerEdge R650 serial 7XK4 uuid 4c4c4544-0044-...
```

The serial numbers say which is which. Give each a name:

```sh
wrath -C . machines accept pending-3f9a12bc04 --as n1
wrath -C . machines accept pending-9d0e41ab27 --as n2
wrath -C . machines accept pending-51c7f0e8aa --as n3
```

With more roles than one, `--role` says which. That lists them in `machines.toml`, each with its
role, its UUID and its TPM, and makes a hardware profile of each in `hardware/`, with the drivers
and firmware it needs. If they're all the same model, you can write one profile and give `accept`
its name with `--hardware`. This is the moment to commit.

## Install them

Each needs an invite of its own, since a pending machine's place in the network ends with the
installer. Pick a passphrase for the disks too, which is for when a TPM can't unlock its disk:

```sh
read -rs passphrase && printf %s "$passphrase" > ~/lab-private/passphrase
starmole invite --name n1 --tags node > ~/lab-private/n1
wrath -C . install --host pending-3f9a12bc04 --join ~/lab-private/n1 \
  --passphrase-file ~/lab-private/passphrase --reboot
```

wrath builds n1's system on the desk, or fetches it, and sends it over. It asks once before it
touches the disk, and `--yes` skips that. A disk with partitions on it is refused unless you add
`--wipe`. With `--reboot` the machine then starts its own system from the disk, and joins as n1.

Do the same for n2 and n3, each with its own invite and pending name, at the same time if you like.
When they're all in, keep the passphrase somewhere safer and remove `~/lab-private`.

`starmole status` shows n1, n2 and n3 when they're up. You can stop dnsmasq and the web server now.

## Make the cluster

```sh
wrath -C . cluster create lab n1 n2 n3 --keys-for ~/.ssh/id_ed25519.pub
wrath -C . cluster status lab
mkdir -p ~/.kube
wrath -C . cluster kubeconfig lab > ~/.kube/lab
export KUBECONFIG=~/.kube/lab
kubectl get nodes
```

`create` shows what it found and asks before it does anything. It leaves a file called
`lab-keys.age`, a copy of the cluster's keys that only your SSH key opens. Keep it safe: with a
snapshot of the cluster, it's what brings it back if you lose every control plane.

From here it's the same cluster as in [Your first cluster](first-cluster.md#run-something-on-it),
which goes on with running an app, changing the machines and switching one off.

## When something doesn't work

Follow the machine's way in, and see how far it got:

- **dnsmasq prints nothing as the machine starts:** the machine isn't asking, or the desk isn't
  hearing it. Look at network boot in its firmware, and at the desk's firewall. If dnsmasq itself
  won't start because an address is in use, another one is running on the desk.
- **iPXE starts but stops:** it can't get something from the web server. From another machine, `curl
  http://10.0.0.5:8080/installer/boot.ipxe` should print a script.
- **The installer starts, but isn't in `wrath machines pending`:** see that the ids in
  `installer/system.toml` are right, and that the invite hasn't expired or been used up. A network
  card that needs firmware also ends here.
- **The cluster isn't well:** `wrath -C . cluster status lab` says what's wrong, and on which
  machine.

## Adding and replacing machines

For another machine, make a new pending invite if the first has run out, put it in `autoexec.ipxe`,
start the two servers and turn the machine on. Accept and install it, and then
[let it in to the cluster](kubernetes.md#make-a-cluster).

To install n1 again, boot it from the network. `wrath machines pending` says `is n1` after its line,
because its TPM proves it, so you go straight to installing it, with `--replace` for its
invite and `--wipe` for its disk.

## What it doesn't do yet

- **Pick roles by itself.** You accept each machine by hand.
- **Boot from the network with Secure Boot on.**
- **Turn machines on.** wrath doesn't talk to management controllers, so use their own tools for
  power and for booting from the network once.

## Where to go next

- [Resetting a machine](installing.md#resetting-a-machine): installing it again without the network
  boot, from a partition on its own disk.
- [Signing in by identity](installing.md#signing-in-by-identity): machines that join by themselves,
  without an invite each.
- [Kubernetes](kubernetes.md): workers, access, backups and upgrades.
