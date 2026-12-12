# 0058: Kernel modules from outside the kernel

Status: accepted, 2026-12-12; built.

## Context

Some things a machine needs are kernel modules the kernel doesn't carry: ZFS first, and later
others like it (v4l2loopback, a vendor's driver, bcachefs now that it left the kernel). Other
distributions build them with DKMS, on the machine, after a kernel update, and find out then
whether they build. A machine whose root is on ZFS that boots a kernel its module didn't build
for doesn't come up.

wrath pins the kernel like any other package, so a module can be built against that exact kernel
ahead of time, by the same builder, and cached like anything else. The kernel's modules reach the
system from the `linux` package alone today: `/lib/modules` links to it at boot, and the initrd
copies its tree.

## Decision

### A module is a package built against the kernel's build tree

`linux-dev` is the tree a module builds against: the kernel's source prepared with `linux`'s own
`.config`, so what it builds loads into that kernel. A module's recipe depends on it and installs
its `.ko` files under `lib/modules/<version>/extra`. The recipe is an ordinary one, in the set,
and builds once for every machine with the same kernel.

The kernel recipe only keeps its `Module.symvers` too. Making `linux-dev` from `linux`'s
configuration, rather than keeping the kernel's build directory in `linux`, keeps the build tree
out of every system that doesn't need it.

### The configuration names the modules, and the system indexes them with the kernel's

`kernel.module_packages` lists module packages. A module of grapes can add to it, as `zfs` does.
A system with none has the kernel's tree as before, unchanged. A system with some gets one more
step where its initrd is made: the kernel's modules and theirs copied into one tree, indexed by
`depmod`, and stored by what's in it. A module package built for another kernel, or with a file
the kernel has too, is refused there. `/lib/modules` and the initrd both use that tree, so a
module the root needs loads in the initrd the way the kernel's own do. Like the kernel, a
changed module package takes a reboot, and the plan says so.

### A kernel its modules don't build for is never applied

Updating the kernel rebuilds `linux-dev` and every module against it. One that doesn't build
fails the plan, before anything is applied, with the module's build log. The machine keeps the
kernel it has until the module catches up, and says so; nothing boots without its root's
filesystem.

### ZFS, the first

`zfs-kmod` is the module and `zfs` its tools, and the `zfs` module adds both. A filesystem in
`filesystems` can be a pool (`format = "zfs"`), whose subvolumes are datasets. Its datasets have
legacy mount points and mount from fstab like any other filesystem, so the mounts a
configuration lists are the ones it has. The initrd imports a pool that the root, the store or
the kept state is on, with a unit of its own that waits for the members and that those mounts
require; the system imports the rest at boot by scanning. Encryption stays LUKS under the pool:
ZFS's own can't be unlocked by systemd with a TPM, and LUKS keeps every unlock method the same
for every filesystem.

### Signing follows the kernel

When the kernel's modules are signed (0054), so are these: `linux-signed` signs the module
packages a system names along with the kernel's own, with the same key. A module from outside
the set has to be in the set to be signed, which 0054 already says.

## Alternatives

- DKMS on the machine. It builds after the update instead of before it, needs a compiler and
  the kernel's headers on every machine, and its failures show up at the next boot.
- Building ZFS into the kernel package. Every ZFS update would rebuild the kernel, and every
  machine would carry ZFS whether it used it or not.
- Running `depmod` over a merged `/run/system/lib/modules` the way indexes run over `share`.
  The kernel's tree is large and versioned, and depmod needs the version; one step that builds
  the tree is simpler than teaching indexes both.

## Consequences

- One more step in a system's build, only when it names modules.
- Each module recipe pins its own version, which has to support the pinned kernel. A kernel
  bump waits on the modules a machine names, and the plan says which one.
- ZFS is licensed under the CDDL. The public cache carries `zfs-kmod` as a package of its own,
  built for the cache's kernels in its CI and signed like every other build. It reaches only
  machines that turn ZFS on, so the kernel and the module are never one artifact anyone gets by
  default.

## Open

- A recipe field saying a package isn't redistributed, which the cache's CI would honor, for a
  module whose licence forbids it.
