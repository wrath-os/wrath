# 0048: A verified store, instead of A/B partitions

Status: to investigate, 2026-12-01.

## Context

A Kubernetes node managed over an API (0046, 0047, design/fleet.md) needs what image-based node
systems get from two partitions and a sealed image:

- A switch that can't be left half done: the machine boots the old system or the new one.
- Integrity: what runs is what was built, checked by the kernel, with tampering visible.
- A fallback that always boots.

wrath already has most of this without partitions. Generations are UKI boot entries (0022, 0024,
0042), boot counting falls back to the last good one (0045), a plan diffs two generations and
gives each change a tier, `try` reverts unless confirmed, packages carry no activation scripts
(0044), and secrets are filled in on the machine and never reach the store. Updates fetch only
the paths that changed, from a signed cache (0038), which two full slots can't match.

What it lacks is the integrity part. The store is plain files on ext4 or btrfs (`store.md`),
nothing checks them at boot, and anything running as root can write to it. On a machine reached
over a network API, that's the gap between "rolls back cleanly" and "can show it runs what was
built". 0042 lists sealing the root as later; `ideas.md` has fs-verity as an idea.

This records a direction to investigate, for servers first, and whether it fits every Linux
machine.

## Direction

Four layers, each useful without the next.

### 1. Only wrath writes the store

The store is mounted read-only for the whole system. wrath's own units (the agent, switches,
`follow`) get a writable mount in their namespace, with `ReadWritePaths=` or a private bind
mount. A root process outside those units can still remount, so this narrows the ways in rather
than closing them; layers 2 and 3 make a write visible.

### 2. fs-verity on every store file

Each file in a store path gets fs-verity when it's installed, so the kernel checks every page as
it's read and refuses a read of content that changed. A path counts as installed only once every
file has verity and its digest matches the path's record.

The digest is a pure function of a file's final bytes (sha256 over 4 KiB blocks, no salt), so it
can be worked out anywhere. Store paths are fixed, so the bytes after references are filled in
are known wherever the path was built. The builder records each file's digest in the trace, and
the cache signs it with the rest (0038). Installing fills in references, enables verity, and
compares what the kernel measures against the signed digest. A locally built path gets its
digests from the local builder.

fs-verity by itself detects changed content and nothing more. A file can still be replaced by a
new file without verity, renamed, or have its mode changed. Something has to check that each
file has verity and the expected digest: the sealed image for the booted generation (layer 3),
`wrath verify` for the rest, and optionally an IPE policy (below).

### 3. The booted generation is sealed

Switching writes a composefs image for the generation: an erofs file with the metadata and the
fs-verity digest of each file, pointing at the objects in the store. Its digest goes on the UKI's
command line, and the UKI is signed (0042), so Secure Boot covers the root's contents: firmware
checks the UKI, the UKI names the image, the image names each file's digest, and the kernel
checks each page.

The image also covers what fs-verity leaves out: directories, links, modes and ownership. With
overlayfs's `verity=require`, a file whose backing object lacks verity or has another digest
fails to open with EIO, which closes the replacement gap for the booted generation.

The image covers the booted generation only. A live switch, `try`, or a program run ad hoc uses
paths outside it, and layer 2 still checks those page by page. `status` says when the running
generation differs from the booted, sealed one, and which units wait for a restart.

### 4. Servers get built generations

A server in a fleet doesn't evaluate. CI builds each role (design/fleet.md), and the coordinator
sends a signed generation root; the agent fetches its closure, checks it, and switches. The
`have`, `send` and `apply` verbs already do this for `--host` (0047), so this changes what the
fleet flow sends, and the node needs no Starlark and no configuration checkout. Machine values
and secrets are still filled in on the node.

CI also signs the role's UKIs, and the server holds no db key. 0042 signs on the machine, so
root on a running machine can sign a generation of its choosing and keep it across reboots;
taking the key off the machine means a reboot always comes back to something CI built.
Desktops keep signing on the machine, since they build their own generations.

### Updating without rebooting

The tiers stay as they are. On a node they map to:

- Live: files and reloads. Restarting containerd or the kubelet is live; pods keep running.
- Soft reboot: glibc, systemd, anything PID 1 holds. `systemctl soft-reboot` restarts userspace
  without the kernel. It still restarts pods, so it goes through cordon and drain.
- Reboot: the kernel and initrd, with the same leases and guards.

kexec is left out: soft reboot covers userspace changes, and a kernel change gets a real boot
with firmware and boot counting.

### Collecting garbage

Keep the last N generations, every generation a boot entry names, and every path a running
service has open. `store.md` still lists collection as open; this adds the boot entries and the
sealed images to what it must keep.

## Desktops and laptops

Layers 1 to 3 seem to fit any Linux machine:

- Layer 1 needs nothing from the person. Builds already go through wrath.
- Layer 2 is per file, so live switches, `wrath run` and a development shell keep working.
  btrfs and ext4 both support fs-verity.
- Layer 3 needs Secure Boot to mean anything, and the Framework already has it (0042). Writing a
  composefs image per generation costs a few MB of metadata.

Layer 4 is for servers only. A desktop evaluates its own configuration, because the person is
there and edits it.

What could make it fit badly, to find out:

- A development store under `build/work` stays unverified; only `/wrath/store` gets this.
- Large local builds pay for computing digests once per file at install.
- Home files linked from the store are covered; files filled in on the machine (`/etc` text with
  secrets or machine values) aren't, by design, since they never enter the store.

## Optional, per store

Verification is a property of a store, decided by where it lives, and nothing else in the model
depends on it. Digests are always recorded in traces, since working them out costs one hash pass
and they're the same on every platform; a store that can't use them ignores them. Stores without
it:

- macOS, which has no fs-verity, for projects there later (`ideas.md`). Its own checks, signed
  executables and a read-only volume, may cover part of it.
- tmpfs, so a live image or a VM running from RAM.
- XFS and ext4 made without `-O verity`. The disks module should make ext4 with it.

A store says whether it verifies, and `status` shows it, so a machine that expected it and
didn't get it is visible. A machine's configuration can require it, which makes a switch on a
store without it fail instead of passing quietly.

## What it guarantees

With all four layers on a server:

- Only a generation CI built and signed can boot. The firmware checks the UKI, the UKI names the
  sealed image, the image names each file's digest, and the kernel checks each page as it's
  read from disk, every time, which also catches a disk going bad.
- A reboot clears a compromise of the running system: what boots comes from CI, and the
  machine can't sign anything else.
- Changes between boots are visible: `status` shows the running generation against the booted,
  sealed one.

What it doesn't guarantee:

- Between a live switch and the next reboot, the running generation is outside the sealed
  chain. Its files are still checked by fs-verity against signed digests, but the check is done
  by wrath, as root, in userspace. Rebooting closes the window.
- How little runs on the host is up to the configuration. A minimal server role can get close
  to an image with no shell and few programs; nothing forces it.
- On a machine that signs its own generations (a desktop, or 0042 as it stands), root can make
  a generation that boots. fs-verity then detects tampering and doesn't stop persistence.

Image-based node systems give the first two by shipping the whole OS as one signed image, with
every update a new image and a reboot. This gets them with updates that fetch only changed
paths, live and soft-reboot tiers, and the same tool from laptop to node.

## Running from RAM

An image-based system can keep the whole OS in the UKI's initrd: a compressed root of some tens
of MB, loaded from the boot partition and checked once by the firmware, then never read from
disk again. Its kubelet, etcd and workloads run as containers from a writable partition, so the
OS itself stays small.

What that gives:

- One signature covers everything: contents, directories, modes and links, with no per-file
  machinery to get right.
- The disk doesn't matter after boot. Tampering with or corrupting the boot partition changes
  nothing until the next boot, when the firmware rejects it. There's no root filesystem to check
  or wear out, and a failing data disk doesn't take the OS with it.
- Immutable by construction: the root is a read-only image in memory, with nowhere on disk to
  write the OS to.
- The same image boots with no disk, from the network or a USB stick.

With layers 2 and 3 the security difference mostly goes away, since pages are checked on every
read either way. What remains is simplicity: one well-understood check against a chain of newer
kernel features. For a generation, running from RAM costs too much:

- A server role is hundreds of MB and a desktop several GB, held in RAM for good, and firmware
  gets slow and sometimes buggy loading UKIs that large.
- Every generation becomes a whole image on the ESP, which brings back A/B with whole-image
  updates and loses sharing between generations.
- No live tier: the running OS is a sealed blob, so every change is a reboot.

Running from RAM fits small, self-contained images where the simple argument wins: the base
system that enrols, wipes and reinstalls (design/fleet.md), the live and installer images (whose
store is already on tmpfs), and diskless nodes later. Generations use the verified store.

## Found so far

Probed on Linux 7.3, btrfs, as an ordinary user (2026-12-01):

- The kernel's digest matched one worked out offline for an empty file, one block, a short
  script with a store path in it, and a 3.3 MB file with two tree levels.
- After enabling, opening for write fails with EPERM. chmod, hard links and rename still work,
  and a hard link shares the verity.
- Replacing the file by renaming another over it works, and the new file has no verity
  (ENODATA when measured). That's the gap layer 3 closes.
- Enabling needs no root, only a read-only open and no writer.

From the kernel documentation: btrfs supports it since 5.15, ext4 since 5.4 with the `verity`
feature at mkfs or by tune2fs; copying or restoring a file loses verity; direct I/O falls back
to buffered; built-in signatures are discouraged in favour of checking in userspace or IPE.
OSTree's estimate for reads with verity on is around 4% slower, unmeasured.

## To find out

1. What the per-path record looks like next to the trace, and how `wrath verify` reports.
2. Whether an IPE policy is worth it for paths outside the sealed image: allow execution only
   from the booted image or from files with verity. Digests in an IPE policy would change with
   every generation, so a rule on "has verity" plus `wrath verify` may be enough.
3. What the composefs tools cost in the core: `mkcomposefs` as a packaged program called at
   switch time keeps the core small. The aim is under a few hundred lines in the core.
4. How a store that predates this gets verity: enable it path by path, in the background.
5. Boot time with composefs on a large generation against plain files (`store.md` step 11 was a
   small one).
6. Whether layer 1 survives everything wrath runs as root today, such as `wrath install` from
   the live image.
7. What in a UKI is per machine (the command line, the root's identity, the PCR policy), and
   whether CI signs one UKI per role with those kept out, or one per machine.

## Order

1. Layer 1, which is a small change to wrath's units and the mounts.
2. Layer 2, with a scenario that changes a byte in a store file and expects the read to fail.
3. Layer 4, with the fleet flow (design/fleet.md).
4. Layer 3, with a scenario that boots a sealed generation and refuses a tampered image.

## Rejected

- A/B partitions. Two full slots per machine, a whole image per update, and no live tier. The
  store already gives atomic switches and fallback; the missing piece is verification, which
  layers 2 and 3 add.
- dm-verity over a root partition. It needs an immutable image per generation, which brings back
  the A/B shape.
