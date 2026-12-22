# Disks and encryption

A machine's disks are described in its configuration like everything else: what partitions they
have, which filesystems go on them, what's encrypted and how it unlocks. `wrath install` lays the
disks out from that description. On an installed machine, wrath mounts and unlocks what the
configuration describes, but never repartitions a disk, so a new layout means installing again.

## Describe the disks

Disks go in the configuration like everything else:

```toml
# One encrypted disk: a boot partition and a btrfs filesystem on the rest.
[disks.main]
partitions.esp = { size = "1G", format = "vfat", mount = "/boot" }
partitions.system = { size = "rest", encrypt = true }

[filesystems.root]
on = ["main.system"]
subvolumes."@root" = { mount = "/" }
subvolumes."@wrath" = { mount = "/wrath" }
subvolumes."@home" = { mount = "/home" }
```

The disk is described by what it should hold, not by its device path, so the same description
works on machines with different hardware. `wrath install` matches the machine's disks to it,
and refuses to guess when more than one would fit. Two disks with btrfs RAID 1 across them works
too:

```toml
[disks.nvme]
devices = { count = 2, kind = "nvme", at_least = "500G" }
```

## Choosing a filesystem

A filesystem that spans partitions, or has subvolumes, goes under `[filesystems]`. It's btrfs
unless it says `format = "zfs"`. A partition can also have a filesystem of its own, `ext4`,
`xfs`, `btrfs` or `vfat`, with `format` and `mount` on the partition itself.

|                                   | btrfs          | ZFS                | ext4 or xfs    |
| --------------------------------- | -------------- | ------------------ | -------------- |
| On one disk                       | yes            | yes                | yes            |
| Mirrored across two disks         | `raid = "raid1"` | `raid = "raid1"` | no             |
| Subvolumes or datasets            | yes            | yes                | no             |
| Checksums, snapshots, compression | yes            | yes                | no             |
| Part of the kernel                | yes            | built alongside it | yes            |

btrfs is the default and what's tested most, root, store and `/home` included, so start there
unless you have a reason not to. Pick ZFS if you already know it and want its tools, such as
`zfs send` to copy snapshots to another machine. ext4 and xfs suit a partition that only holds
data, such as a second disk for backups or a database.

The store, `/wrath`, can go on any of them. Put it in a subvolume of its own, as the examples
here do, so it can be mounted on its own early in boot.

### A partition of its own

```toml
[disks.data]
devices = { kind = "sata", at_least = "2T" }
partitions.backup = { size = "rest", format = "xfs", mount = "/var/backup", encrypt = true }
```

A partition with a filesystem needs a mount, and one with a mount needs its filesystem; `check`
says so when one is missing. `options` adds mount options to a partition, a filesystem or a
subvolume, such as `options = ["noatime"]`.

### Swap

Swap can be a partition, encrypted like the rest:

```toml
partitions.swap = { size = "16G", format = "swap", encrypt = true }
```

Or it can be compressed memory, which needs no partition and suits most machines with enough
RAM:

```toml
[zram]
enable = true                         # half the RAM by default, `size = "ram / 4"` for less
```

### Base

Base is the machine's own configuration as a live system, on a partition of its own, with an
entry in the boot menu beside the generations. Starting it gives the same tools the installer
has, so the machine can be reinstalled without a USB stick:

```toml
partitions.base = { size = "8G", base = true }
```

It goes on the first disk, with no filesystem, mount or encryption of its own. `wrath install`
writes it, and each switch writes it again when the live system changed, so it doesn't fall
behind on kernels. The entry is never the default; a switch that stops while writing base
leaves no entry, and the generations boot as before. On a machine with a TPM, install also
keeps the machine's identity on the boot partition, sealed to that TPM, so base can open it
there and nowhere else. Base isn't signed for Secure Boot yet.

### With a disk missing

A filesystem mirrored across two disks still boots when one of them is gone: it waits for both,
then mounts from what's there and says so. That's `degraded = "boot"`, the default. On btrfs,
`degraded = "stop"` waits instead, until someone boots it by hand, for when you'd rather know
before running on one disk. A ZFS pool always imports with a member missing, so it only takes
`boot`.

### ZFS

A filesystem can be a ZFS pool instead, named after it, with datasets where btrfs has
subvolumes. Here the root is on a mirror across two encrypted disks:

```toml
[disks.main]
devices.count = 2
partitions.esp = { size = "1G", format = "vfat", mount = "/boot", on = "first" }
partitions.system = { size = "rest", encrypt = true }

[filesystems.rpool]
format = "zfs"
raid = "raid1"                        # a mirror; leave it out to spread over the disks
on = ["main.system"]
subvolumes.root = { mount = "/" }
subvolumes.home = { mount = "/home" }

[zfs]
pools = ["rpool"]                     # scrubbed monthly and trimmed weekly
```

`wrath install` makes the pool, compressed with zstd, and its datasets. Encryption is LUKS
under the pool, so the TPM, recovery keys and unlocking over SSH work as they do for btrfs. A
mirror with a dead disk still boots, from the other, and `zpool status` says which is gone. A
disk that fails while the machine runs, or is gone when it boots, is also a `disk_failed` event,
which [`notify`](setting-up.md#what-a-good-boot-takes) sends wherever you said.

ZFS's kernel module is built for the system's kernel along with it. When a kernel update comes
along that ZFS doesn't build for yet, the plan fails before anything changes and the machine
keeps the kernel it has. Pools that aren't on the machine's own disks, such as one made by hand
later, are found and imported at boot as long as `[zfs] enable = true` is set.

The installer needs ZFS too: build it from a configuration with `[zfs] enable = true`.

### Disks replicated to other machines

DRBD keeps a disk the same on two or more machines, block by block, over the network. Each
machine describes the same resource, with every node in it:

```toml
[services.drbd]
enable = true

[services.drbd.resources.data]
device = "/dev/drbd0"     # what you use, as any disk
disk = "/dev/sdb"         # the disk under it on this machine
nodes.db-1 = { id = 0, address = "10.0.0.11" }
nodes.db-2 = { id = 1, address = "10.0.0.12" }
```

Write its metadata once on each machine with `drbdadm create-md data`, the way a pool is made by
hand. From then on the resource comes up at boot. Make one machine primary with
`drbdadm primary data` and put a filesystem on `/dev/drbd0` there; the others keep a copy. Like
ZFS, DRBD's module is built for the system's kernel, and a kernel it doesn't build for is never
applied.

## Encryption

`encrypt = true` means LUKS, with a passphrase you type at boot. Add this to have the TPM unlock
it instead:

```toml
[unlock]
tpm2 = true
```

Of note: without Secure Boot (below), the TPM unlock only checks the Secure Boot state (PCR 7),
so anyone with the machine in their hands can boot something else and get the key. Fine for a
desktop at home, not fine for a laptop you travel with. A passphrase doesn't have that problem.

A laptop can ask for a PIN along with the TPM, so the key can't be had from the TPM alone, even
from a stolen machine. It's shorter than a passphrase, and the TPM locks out guessing:

```toml
[unlock]
tpm2 = true
pin = true
```

`wrath install` asks for the PIN, and `sudo wrath unlock enroll` changes it.

### Security keys

A FIDO2 security key, such as a YubiKey, can unlock the disks instead of the TPM. The key goes
with you, so a machine left behind stays locked:

```toml
[unlock]
fido2 = true
```

`wrath install` enrolls the key plugged in, and asks you to touch it, once for each encrypted
partition. At boot, plug it in and touch it when asked, with its PIN first if it has one. Without
the key, the passphrase works as before. To add a spare key later, plug it in and enroll it with
the passphrase, for each encrypted partition:

```sh
sudo systemd-cryptenroll --fido2-device=auto /dev/disk/by-partlabel/main0-system
```

A disk unlocks with the TPM or a security key, so set `tpm2` or `fido2`, not both.

### Recovery keys

Install also makes a recovery key for each encrypted disk. It unlocks the disk wherever the
passphrase is asked for, for when the passphrase is forgotten or the TPM stops unlocking. It's
shown once, and kept on the boot partition encrypted to `system.secret_recipients`, except the
machine's own key, so the machine can't read it but you can, from any machine with your key:

```sh
sudo mount /dev/sdb1 /mnt            # the locked machine's boot partition, or its /boot
wrath unlock recovery-key --from /mnt
```

`sudo wrath unlock recovery` makes new ones, replacing the old, and is how a machine installed
before this gets them. To keep them somewhere else, say so:

```toml
[unlock.recovery]
keep = "print"                        # shown once, kept nowhere; or "none" for no recovery key
command = ["store-recovery-keys"]     # or a program that takes them instead
```

A program in `command` gets `NAME KEY` lines on its standard input and the machine's name as its
argument, so a password manager's command line, or a module that brings one, can file them away.

When a boot can't reach its disks, the machine gives a shell on its console to fix things with.
Where the TPM unlocks the disks, the TPM first stops unlocking them for that boot and any disk
unlocked already is locked again. The shell then opens the disks only with a recovery key or the
passphrase, so someone at the console of a stolen machine gets nothing from it.

### Secure Boot

A machine can boot only what it signed itself, with keys of its own. Every switch signs the boot
loader and each generation's image, and the TPM hands over the disks' key only to the initrd of an
image the machine signed. Each image carries a policy signed with the machine's key, so a new
generation needs no new enrollment, and nothing booted any other way gets the key.

Before turning it on, check that nothing in the machine needs Microsoft's keys. A graphics or
network card with firmware of its own needs them, and shows nothing once the firmware trusts only
the machine's keys. On the machine:

```sh
sudo /run/system/systemd/lib/systemd/systemd-pcrlock log | grep -i driver
```

Lines naming `efi-variable-driver-config` are the Secure Boot settings themselves and are fine.
Anything else, such as a driver loaded from a card, means that card needs Microsoft's keys; leave
Secure Boot off on that machine for now. Laptops and machines with integrated graphics usually
show nothing more.

Then, for a machine called `framework`:

1. Make its keys, along with its host key if it doesn't have one yet:

   ```sh
   wrath secret machine framework
   ```

   They're kept encrypted in `secrets/machines/framework/`: what the machine signs with, for the
   machine and `system.secret_recipients`, and the keys that change what its firmware trusts, for
   every recipient but the machine.

2. Turn it on in the machine's configuration:

   ```toml
   [boot]
   secure_boot = true
   ```

3. On the machine, switch to it:

   ```sh
   sudo wrath apply
   ```

4. Restart into the firmware's setup screen and put Secure Boot in setup mode. It's usually
   under Security or Secure Boot. Deleting only the platform key (PK) does it and keeps the list
   of revoked boot loaders; "Erase all Secure Boot settings" works too. Leave "Restore factory
   keys" alone, which puts Microsoft's back. Some firmware, such as the Framework's, also needs
   "Enforce Secure Boot" turned on. Save and restart.

5. Pick "Enroll Secure Boot keys" in the boot menu. It warns that this can leave the machine
   unable to boot, which the check above rules out. The machine restarts with Secure Boot on and
   asks for the disks' passphrase once, since the TPM sees a different boot.

6. Once it's up, have the TPM unlock the disks again, now only for images the machine signed, and
   check that Secure Boot is on:

   ```sh
   sudo wrath unlock enroll
   bootctl status | grep 'Secure Boot'
   ```

   It says `enabled (user)`.

If the machine won't boot, turn Secure Boot off in the firmware's setup screen. It boots the same
images unsigned, and the passphrase still unlocks the disks.

While the firmware has Secure Boot on, wrath won't switch or roll back to a system without
`secure_boot = true`, since the firmware would refuse to start it.

The images also attach only the disks whose volume keys the machine recorded. A disk swapped in
with the same labels and UUIDs, which the TPM would hand the key to all the same, is refused, even
given the passphrase. Install records the keys; for a machine installed before, the
`wrath unlock enroll` in step 6 does.

The TPM only unlocks the disks while the boot looks the same to it. A firmware update, or a
machine's first boot from a unified kernel image (wrath says so when it switches), changes that,
and the next boot asks for the passphrase. Once it's up, have the TPM unlock them again:

```sh
sudo wrath unlock enroll
```

### Unlocking over SSH

A server in a rack, or any machine you're not sitting at, can ask for its passphrase over SSH
instead. List the keys that may log in:

```toml
[unlock.ssh]
authorized_keys = ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHVXpgKZYrIfk13p8f+bhA/aS4Nmuwmf3RaZssxOmr/3 me"]
```

At boot the initrd brings up the wired network with DHCP and listens on port 2222
(`unlock.ssh.port`). Log in as root and answer the prompt:

```sh
ssh -p 2222 root@server systemd-tty-ask-password-agent --query
```

The initrd presents a key of its own, the machine's initrd key, so you can tell it's really your
machine before you type anything. `wrath secret machine` makes it ahead along with the host key
and prints it, or install makes one and prints it. It's kept sealed to the machine's TPM next to
the boot loader, so a copy of the ESP doesn't give it away.


## Keeping only what you list

With `state.path` set, `/` is memory and is erased at every boot, and only what the
configuration lists is kept (see
[Starting clean at every boot](setting-up.md#starting-clean-at-every-boot)). The path needs a
mount of its own, such as a subvolume:

```toml
[filesystems.root]
on = ["main.system"]
subvolumes."@keep" = { mount = "/keep" }
subvolumes."@wrath" = { mount = "/wrath" }
subvolumes."@home" = { mount = "/home" }

[state]
path = "/keep"
```

There's no `@root` here, since `/` isn't on the disk at all.

## Two complete layouts

A laptop: one disk, encrypted, unlocked by the TPM and a PIN, with swap in compressed memory:

```toml
[disks.main]
devices = { kind = "nvme" }
partitions.esp = { size = "1G", format = "vfat", mount = "/boot" }
partitions.system = { size = "rest", encrypt = true }

[filesystems.root]
on = ["main.system"]
subvolumes."@root" = { mount = "/" }
subvolumes."@wrath" = { mount = "/wrath" }
subvolumes."@home" = { mount = "/home" }

[unlock]
tpm2 = true
pin = true

[boot]
secure_boot = true                    # once its keys are made, see Secure Boot above

[zram]
enable = true
```

A server in a rack: two disks mirrored, unlocked over SSH, still booting with a disk gone:

```toml
[disks.nvme]
devices = { count = 2, kind = "nvme", at_least = "1T" }
partitions.esp = { size = "1G", format = "vfat", mount = "/boot", on = "first" }
partitions.system = { size = "rest", encrypt = true }

[filesystems.root]
raid = "raid1"
on = ["nvme.system"]
subvolumes."@root" = { mount = "/" }
subvolumes."@wrath" = { mount = "/wrath" }
subvolumes."@var" = { mount = "/var" }

[unlock.ssh]
authorized_keys = ["ssh-ed25519 AAAA... you@laptop"]
```

The boot partition is only on the first disk there, so a machine whose first disk dies needs
booting from a USB stick to get going again; the data is all on the second.
