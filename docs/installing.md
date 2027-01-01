# Installing

A machine gets wrath from an installer, booted from a USB stick or [over the
network](netboot-cluster.md), and you install from its own screen or from another machine. All of it
starts with a configuration describing the machine, its disks included. Without one, the installer
asks a few questions and writes one. To only try wrath, run it [in a VM](#in-a-vm).

Fair warning: installing onto disks is tested in VMs, encrypted disks, TPM unlock and all, and
on one real machine so far, my Framework desktop. Expect rough edges, and don't point it at a
disk with anything on it you care about.

## Answering a few questions

Boot the installer stick (see [From a configuration repository](#from-a-configuration-repository)
for building it) and run `wrath install` with nothing else:

```text
No configuration was given, so a few questions make one. Enter takes what's in [].

Disks, of which the one chosen is erased:
  1) /dev/nvme0n1  4T  nvme
Install on disk [1]:
Filesystem, btrfs or zfs [btrfs]:
A desktop or a server [desktop]:
The machine's name [wrath]: framework
Time zone, such as Europe/Stockholm [UTC]: Europe/Stockholm
Keyboard layout, such as se or us [us]: se
Your user name: ann
Your full name: Ann
Your password:
Again:
The disk is encrypted, and the TPM unlocks it. A passphrase unlocks it too,
for when the TPM can't, such as after a firmware update.
Passphrase for the disk:
The same passphrase again:
An SSH public key to log in with from elsewhere, if you have one:
```

Then it shows the disks it will erase and asks once more, a single y, before it touches them.
It installs a desktop on the whole disk, encrypted and unlocked by the TPM, with the passphrase
as the way in when the TPM can't. What it installs is a configuration
like any other, written from grapes' starting desktop, with a hardware profile of what the machine
has. It ends up in `/etc/wrath` as a git repository you own, with `~/system` leading to it:

```sh
cd ~/system
$EDITOR system.toml
sudo wrath apply
git commit -am "Spotify, and the keyboard I like"
```

Your password is on the disk and nowhere in the configuration, so the repository can go on GitHub
as it is.

The answers are kept in `/tmp/wrath-answers.toml` until the installer stops. To install
without encryption, change them there and install from them instead:

```toml
hostname = "framework"
disk = "/dev/nvme0n1"
timezone = "Europe/Stockholm"
desktop = "niri"      # or "none" for a server
keyboard = "se"
encryption = "tpm"    # or "passphrase", or "none"
filesystem = "zfs"    # or "btrfs"

[user]
name = "ann"
full_name = "Ann"
password = "$6$..."   # its hash, as `openssl passwd -6` prints it
```

```sh
wrath install --answers /tmp/wrath-answers.toml
```

The same file installs a machine with nobody there to answer.

## Describe the disks

The configuration says what goes on the machine's disks, along with everything else. One
encrypted disk with btrfs on it:

```toml
[disks.main]
partitions.esp = { size = "1G", format = "vfat", mount = "/boot" }
partitions.system = { size = "rest", encrypt = true }

[filesystems.root]
on = ["main.system"]
subvolumes."@root" = { mount = "/" }
subvolumes."@wrath" = { mount = "/wrath" }
subvolumes."@home" = { mount = "/home" }
```

The disk is described by what it should hold rather than by its device path, so the same
description works on machines with different hardware. `wrath install` matches the machine's
disks to it, and refuses to guess when more than one would fit.

[Disks and encryption](disks.md) has the rest: choosing between btrfs, ZFS, ext4 and xfs,
mirroring two disks, swap, unlocking with the TPM, a PIN, a security key or over SSH, recovery
keys and Secure Boot. Decide on those before installing, since changing the layout later means
installing again.

## From a configuration repository

The simplest way: one installer stick for every machine, with each machine's configuration in a
repository and what it runs in a cache. Build the installer once, on any Linux machine that can
run wrath's builder (see [Getting started](getting-started.md)):

```sh
wrath build --image -C github:wrath-os/wrath//installer -o installer.img
sudo dd if=installer.img of=/dev/sdX bs=4M status=progress conv=fsync
```

Boot the machine from it. It logs root in on the screen. Join a network if it isn't wired
(`iwctl station wlan0 connect "My Network"`), then install what the repository describes for it:

```sh
wrath install -C github:you/machines//framework --disk /dev/nvme0n1
```

The configuration is fetched, and the system with it from the caches it names (`[caches]`, see
[How it works](how-it-works.md)), so the stick carries none of it. The machine records the
repository as where it came from, and upgrades from there, with `[updates]`, from its first
boot. A private repository asks for a GitHub token that can read it. What the caches don't have,
the installer builds, which is slow on a small machine, so build the configuration where the cache
is filled, and push it, first.

To install over SSH instead, copy `installer/` from wrath's repository, let root in with your key,
and build that:

```toml
[services.ssh]
enable = true

[files."/etc/ssh/authorized_keys.d/root"]
text = "ssh-ed25519 AAAA... you@laptop\n"
```

## From an image of the machine

An image of one machine's configuration carries the configuration and the system, built,
which suits a machine with no network, or no cache to fetch from. The first build fetches
what the caches have, a few minutes on a fast connection, and builds the rest:

```sh
./target/release/wrath -C ~/framework build --image --with-configuration -o framework.img
```

Write it to a USB stick (this erases the stick, so double check the device):

```sh
sudo dd if=framework.img of=/dev/sdX bs=4M status=progress conv=fsync
```

Boot the machine from it and log in. The stick runs the system you described, without its disks,
which aren't there yet, and carries the system with them, built and ready to put on the disks:

```sh
sudo wrath install -C /etc/wrath --disk /dev/nvme0n1
```

That lays out the disks with systemd-repart, asks for a passphrase for the encrypted parts,
copies the system over, sets up the boot loader and makes it generation 1. It shows what it's
about to do and asks first. A disk that already has partitions is refused unless you add
`--wipe`.

Install copies the configuration directory to `/etc/wrath` on the new disks. That's the copy the
installed machine applies from, so after the first boot you edit it there (or copy your own
checkout over it) and run `wrath apply`, which builds what's new on the machine itself. A
configuration that says where the machine upgrades from (`updates.from`, see
[Upgrading from a repository](setting-up.md#upgrading-from-a-repository)) isn't copied: the
machine reads it from there, and `/etc/wrath` stays free of a copy that would go stale.

`--name` records the machine's name on it. It's the hostname when `system.hostname` isn't set,
and it's how a configuration shared by several machines tells them apart. `--role` picks which
of the configuration's `roles/` this machine is, for a configuration with roles, and is recorded
too, so later commands on the machine default to it.

## Secrets from the first boot

A machine decrypts its secrets with its SSH host key, and a fresh install makes a new one, so
secrets encrypted to the old key don't decrypt until you add the new one and re-encrypt them.
Make the host key before you build the image instead, and every install uses that one:

```sh
wrath secret machine framework -C ~/machines/framework
```

That keeps the key in `secrets/machines/framework/`, with the initrd's key for unlocking over
SSH, encrypted to `system.secret_recipients` and to a passphrase it asks for, and prints their
public halves: add the host key to `secret_recipients`. Install finds the keys by `--name` or the
hostname, asks for the passphrase, and puts them in the new system, so its secrets decrypt at the
first boot and SSH doesn't warn about a changed host key after a reinstall. `--identity FILE`,
with a key it's encrypted to, works instead of the passphrase, and `--key-passphrase-file FILE`
gives the passphrase without asking.

A machine in a starmole network gets a new starmole key with each install. To have it join the
network by itself at its first boot, make an invite for its name on a machine that can invite,
and give it to install:

```sh
starmole invite --name framework --tags laptop --replace --expires 1d > invite.txt
wrath install --join invite.txt
```

`--replace` gives the name to the new key and revokes the one the machine had before a reinstall.
Install keeps the invite readable only by root, and the machine removes it once it has joined.

## Getting online

A wired connection works out of the box, with DHCP. For wifi, turn it on in the configuration
before you build the image, along with the firmware most laptop wifi cards need:

```toml
[networking.wireless]
enable = true
country = "SE"

[hardware]
firmware = ["linux-firmware"]
```

That runs iwd, on the stick and on the installed system. Join a network with:

```sh
iwctl station wlan0 connect "My Network"
```

iwd remembers networks in `/var/lib/iwd`, and the installed system starts with its own empty
one, so join once more after the first boot. From then on it joins by itself (list
`/var/lib/iwd` under `[state]` if `/` is erased at every boot). `iwctl station list` shows the
interface's name if it isn't `wlan0`.

## In a VM

[Getting started](getting-started.md) has the details. In short:

```sh
./target/release/wrath -C ~/my-machine build --image -o vm.img
qemu-system-x86_64 -enable-kvm -m 2G -bios "$OVMF" \
  -drive file=vm.img,format=raw,if=virtio -snapshot -nographic
```

## Managing it from somewhere else

Once a machine runs wrath you can change it from wherever you have the configuration:

```sh
wrath plan --host root@framework
wrath apply --host root@framework
```

That builds the new system locally, copies over what the machine doesn't have yet over SSH, and
switches it with the new system's own wrath. `NAME` is whatever `ssh NAME` reaches, so your
`~/.ssh/config` applies. The login needs root, or sudo, which asks for its password once.

When both machines are in a starmole network, `--host framework` goes through starmole instead,
with no SSH login or sudo. The machine says who may do what in `[agent] allow`, and starmole
lets those callers reach it:

```toml
[services.starmole]
enable = true

[agent]
allow = [
  { from = "group:admins", verbs = ["*"] },
  { from = "tag:monitoring", verbs = ["status", "logs"] },
]
```

Name callers by `tag:`, `group:` or `node:`, which stay the same when a machine is renamed or
another one gets the same name. `name:` works too. When starmole can't be used, wrath says why,
such as `reaching framework over SSH: it doesn't offer you the wrath agent`, and uses SSH.

`verbs` grants these:

| Grant | What the caller may do |
|---|---|
| `facts`, `status`, `plan` | Read what the machine is, runs, and would change catching up |
| `logs`, `dmesg`, `units` | Read the journal, the kernel log, and the units |
| `bundle` | All of that at once, last three boots included, nothing secret |
| `get:KIND` | What a module's service says of itself; `get` alone, every kind |
| `follow` | Catch up now with what it follows, as the upgrade timer would |
| `reboot` | Reboot, or soft reboot, into what's already chosen |
| `command:NAME` | Run one command a module adds; `command:*` for all |
| `push` | Send any system and switch to it, keep or roll back: an admin |
| `install` | On a live system: be sent a system and install it onto the disks |

`push` is root on the machine, so give it to people, by `node:` or a `group:` someone signs in
to, never to a `tag:` that whoever hands out tags could give anyone; the plan warns when a tag
gets `push` or `*`. Whoever may only `follow` can make a machine catch up sooner, but not run
anything its configuration doesn't say. A switch the agent starts runs in a unit of its own, so
one that restarts starmole or the network still finishes, and `--host` picks it up again when
it reconnects.

The verbs are JSON lines over starmole, which other programs can send too:

```sh
printf '{"verb":"units"}\n' | starmole open --stdio framework/wrath
printf '{"verb":"units","unit":"nginx.service"}\n' | starmole open --stdio framework/wrath
printf '{"verb":"bundle"}\n' | starmole open --stdio framework/wrath > framework-bundle.json
```

`expose = "local"` under `[agent]` keeps the agent to people on the machine itself, for
packages and homes, and `expose = "off"` turns it off.

The starmole console shows each machine you reach this way: what it runs, whether it keeps up with
its configuration, and, where `allow` gives your machine `units` and `plan`, which of its services
failed and what catching up would change. With `follow`, `push` or `reboot`, the page has buttons
to catch up, switch to another generation and reboot, and shows what they do as they do it. With
`logs`, it shows the journal of a unit or of everything, as it's written or from the boot before.
It reads them from the machine, which keeps them, so it has to be up.

## Installing from somewhere else

A machine booted from a live system with the agent, such as the installer with SSH or starmole,
can be installed from wherever you have the configuration:

```sh
wrath install -C ~/machines --host stick --name n1 --role server --disk /dev/nvme0n1 --wipe
```

That builds the system locally, decrypts the machine's keys there with `--identity` or their
passphrase, and sends both through the agent, with the configuration, the disks' passphrase and
an invite from `--join`. The live system lays out its disks and installs, as `wrath install` would
run there, and keeps what it was given readable only by root until install ends. Nothing is
asked on the machine itself, so without `--disk` it matches its disks to the configuration on
its own. When the configuration names no hardware profile, one is made from what the machine
reports. Reboot it when install is done, and it starts from its disks. `--reboot` does that for you,
where `[agent] allow` gives you `reboot` too.

Through starmole, the live system's `[agent] allow` needs to give you `install`. It's for live
systems only: an installed machine refuses it.

For a fleet, installers can join starmole by themselves with one invite for several machines,
which names each `pending-` and its node id:

```sh
starmole invite --uses 50 --prefix pending --tags pending --renew-until 7d --expires 7d
```

A machine that joins with it renews its certificate for 7 days at most, so one nobody accepts drops
off by itself.

Installers take it as `starmole.invite=TOKEN` on the kernel command line, which a network-boot
server hands every machine the same. `wrath build --netboot` makes what the server needs, and
[A cluster over the network](netboot-cluster.md) goes through all of it. An installer whose configuration names the network joins
with it when it starts, and lets in whoever `[agent] allow` names:

```toml
[services.starmole]
enable = true
network = { id = "8a408a64...", issuer = "b0329429..." }

[agent]
allow = [{ from = "group:admins", verbs = ["facts", "install", "reboot"] }]
```

Joining keeps the invite out of the journal, but the kernel logs its own command line, and the
network-boot server serves it to anyone on the network who asks. Whoever sees it can add pending
machines, or use it up, so keep `--uses` and `--expires` low.

Then see what turned up, give one a name and a role, and install it:

```console
$ wrath machines pending
pending-3f9a12bc04  seen 12s ago  Dell Inc. PowerEdge R650 serial 7XK2 uuid 4c4c4544-0042-...
$ wrath machines accept pending-3f9a12bc04 --as n1 --role control-plane
$ wrath install --host pending-3f9a12bc04 --join invite.txt --reboot
```

`accept` writes `n1 = { role = "control-plane", hardware = "n1", uuid = "...", tpm = "sha256:..." }`
in `machines.toml` for you to commit: the firmware UUID it was accepted on, and the digest of its
TPM's endorsement key. It makes the hardware profile from what the machine has, in
`hardware/n1.toml`, unless you name one with `--hardware`, which several machines can share. A UUID is easy to copy, so it only matches machines and proves nothing. The
TPM is checked: `accept` and `machines pending` send a challenge only that TPM can open, made with
tpm2-tools. A pending machine that opens it shows as "is n1", one with only a listed UUID as
"looks like n1", and one that claims n1's TPM and fails as "claims n1's TPM but failed the
challenge". `install --host` finds the entry the same way, so it needs no `--name`, and refuses a
machine that fails. `wrath machines remove n1` revokes n1's starmole key and takes its entry out.

### Resetting a machine

A machine with a [base partition](disks.md#base) can be installed again from the network, keeping
its identity and its name:

```console
$ wrath machines reset n1
reset n1 (node 7c1e..., firmware UUID 4c4c4544-...), erasing its data disks to install it again? y
n1 boots base, which erases its data disks and joins as a pending machine; install it again with `wrath install --host pending-...`
$ wrath install --host pending-9d0e41ab27
```

The request is signed with your SSH key (`--signing-key`, `~/.ssh/id_ed25519` unless you say),
names the machine by its name, starmole node id and firmware UUID, and lasts ten minutes. The
machine takes it only when its configuration lists that key in `agent.reset_signed_by`, which is
apart from the keys it takes releases from, and its agent allows the caller `reset`:

```toml
[agent]
reset_signed_by = ["ssh-ed25519 AAAA... ann"]
allow = [{ from = "group:admins", verbs = ["reset"] }]
```

The agent checks the request, leaves it on the boot partition and boots base once. Base checks it
again with the keys the installed system left there, erases the keys of the encrypted data
partitions (every block too with `--clean`), takes the data partitions off the disk and joins
starmole with a single-use invite made where you ran the command. A machine with a TPM has its
identity sealed there, so `install --host` needs no passphrase for its keys; without one, it
decrypts them as for a first install. A desktop or laptop that grants no `reset` can't be reset
from the network.

Until something is installed again, base is what the machine boots, so a power cut during a reset
only makes it start over.

`wrath machines remove n1 --wipe` does the same and then erases the sealed identity, asks the
firmware to clear the TPM and powers the machine off, before revoking its key.

### Signing in by identity

A machine can get its starmole certificate by itself, by its identity: its host key signs its
node key, and an auth service checks that against the fleet's repository. It joins at its first
boot with no invite, and comes back after a reset, or after being off for longer than a
certificate lasts, with nobody letting it in. On each machine, name the auth service by the node
id `starmole id` prints there, with `addrs = ["10.0.0.2:4433"]` where machines can't look
addresses up:

```toml
[services.starmole.sign_in]
node = "51f8a2c9e3b7d4061f5a8c2e9b3d7046a1f8c5e2b9d6037a4f1c8e5b2d907c64"
```

On the machine that checks, with a checkout of the fleet's repository:

```toml
[services.starmole]
sign_in_service = "/etc/wrath"
```

and once, where the network key is, name it the auth service for the fleet's names and roles:

```console
$ starmole net auth add home --kinds wrath --names 'n*' --tags server,worker --max-ttl 1d
```

A machine signing in gets its name from `machines.toml`, its role as its tag, and a certificate
for a day, which its daemon renews by signing in again. Taking it out of `machines.toml`, or
making it a new identity with `wrath secret machine`, stops that, and it drops off within a day.
The auth service holds no key that decrypts secrets.

With that, a reset needs nobody to finish it:

```console
$ wrath machines reset n1 --install
n1 boots base, which erases its data disks, installs what it ran and reboots; it signs in as n1 once it's up
```

The agent copies the system the machine runs to base before it reboots, so base installs it with
nothing from the network, with the identity sealed to its TPM. The disks get a
passphrase nobody is told: the TPM unlocks them, and a recovery key, where the configuration
keeps one, opens them without it. A machine that doesn't sign in, or has no TPM, is reset
without `--install` and installed with `install --host`.

A machine installed again signs in with a new key, and its newer certificate takes over the name.

## What's missing

- An installer image you can download. Today you build it, once.
- Installing onto the disks directly: what install fetches goes into the stick's store first and
  is copied from there, so the stick needs room for the whole system.
