# Roadmap

Written 2026-12-17. This is the order of work; the decisions say how each piece works, and
`vision.md` where it all goes. `next.md` is the earlier list, kept for its reasoning.

## Two shapes of one system

wrath is a desktop and the system under a fleet of servers.

The desktop is for anyone who wants one that's smooth and well thought out from the first boot:
installed without editing anything, with the pieces a developer reaches for every day already
working together. It's built from modules others can change, replace and add to, so other
desktops can grow out of it.

The fleet is bare metal across several sites, Kubernetes on top, some sites cut off from the
internet. Most of what those servers need from the layer under Kubernetes also makes a desktop
better, so that comes first:

- Everything a machine can tell about its hardware, without logging in.
- What a machine is (its hardware) apart from what it does (its role).
- A kernel and the modules built outside it that move together, so a driver never breaks on a
  kernel update and a kernel fix reaches every machine in days.
- A boot that has to prove itself healthy before it's kept.

What only a fleet needs follows, in the order a fleet hurts without it: installs that carry
everything with them, installing without anyone at the machine, rollouts, then trust in what
runs.

## Where we are

- The Framework is a daily desktop: it follows the cache, rolls back, watches its settings and
  reloads programs. The desktop modules cover most of a working week, set up by hand.
- Projects work for real, wrath's own included.
- Kubernetes: one path for nodes and clusters, upgrades in order, faults and conformance in VM
  scenarios.
- The agent is a machine's API (0057). Machines can follow signed releases and be installed from
  one (0066). One change runs at a time (0067).
- The core is over its budget of 50,000 lines.

## Order

1. **Consolidate.** Remove what nothing uses and move what can be a module into grapes. Done when
   the core is under 50,000 lines; about two weeks at most, so it doesn't swallow the rest.
2. **A full hardware inventory.** Everything the machine can tell about itself: the system's
   vendor, model and serial; CPUs with sockets, cores, NUMA nodes and flags; memory down to the
   modules; GPUs and other accelerators with their model and memory; disks with model, serial,
   size, kind, slot and health; interfaces with driver, address, speed, link, SR-IOV and LLDP
   neighbours; every PCI and USB device; firmware and BMC versions; TPM, Secure Boot and IOMMU
   state. One versioned JSON report, the same from the installer image as from an installed
   system, through the agent's `facts` and in `wrath status`. Where something can't be read, the
   report says so and why. Done when the installer reports a machine's GPUs, disks and interfaces
   as fully as the installed system does, checked in a scenario with emulated devices.
3. **Hardware profiles.** A profile says what a machine is: its kernel line, kernel arguments,
   firmware, interface names pinned by path or address, IOMMU, hugepages and quirks, and what in
   the inventory it matches. A role says what the machine does, and `machines.toml` pairs the
   two. First profiles: the Framework, the test VM and a plain server. Done when the Framework's
   configuration has no hardware conditions left and a scenario swaps a VM's profile without
   touching its role. Needs a decision first.
4. **Kernel lines with their modules.** Once several versions of a package exist (0065), a
   profile picks a kernel line, and modules built outside the kernel (0058: GPU drivers, ZFS,
   DRBD) are built against it and locked with it. A scenario measures a kernel fix from the patch
   to machines running it.
5. **Boot health as an acceptance check.** Checks per role (links up, time synced, the node
   ready) decide whether a boot is kept, the agent reports them, and a Kubernetes node joins only
   once they pass.
6. **A desktop from the first install.** The installer asks a few questions (disk, user, keyboard,
   time zone), picks a hardware profile from the inventory, and leaves a desktop that works
   without editing anything: display, sound, network, Bluetooth, printing, fingerprint where
   there's a reader, a launcher, notifications, a terminal and editor, the developer tools set up
   together, and a consistent look. Then the configuration it wrote is the user's to change, with
   the same plan and rollback as everything else. Done when a VM goes from the installer to a
   working desktop with no editing, and the Framework installs the same way.
7. **Release bundles.** `wrath release bundle DIR` writes a release, its signatures and every
   store path its systems need; machines and installers read the directory as a cache. One
   signed bundle per release, for every site, with or without a network. A scenario runs with the
   network off.
8. **Installing without anyone there.** The installer image boots from the network, reports its
   inventory, installs a release with no questions and enrols with its TPM identity (`fleet.md`,
   step 4). Rules match the inventory to a role and a hardware profile, such as "a GPU with at
   least 80 GB of memory makes a GPU worker" or "three or more NVMe disks make a storage node".
   Until there's a coordinator, a match is proposed as a pull request to the fleet repository
   and accepted with `wrath machines accept`. Serving the network boot stays outside wrath; wrath
   provides the image and what it expects. The network boot, enrolling and installing from afar are
   built (0070, 0073); the rules are left.
9. **Rollouts.** Machines that go first, halts, your own checks, turns for etcd (0072; `fleet.md`,
   step 3). Built.
10. **Trust in what runs.** One Secure Boot image per role, signed by CI, with what's particular
    to each machine sealed to its TPM; measured boot; the TPM identity attested when a machine
    enrols and when it asks for secrets.
11. **The coordinator.** Collecting signatures, approvals by role, accepting matched machines by
    rule, heartbeats and history, beside what machines already do on their own.
12. **aarch64 Linux.** Bootstrap the seed in the background, on night builds, from now on; then
    scenarios on aarch64.

Beside the order, whenever it fits:

- **Server modules in grapes:** LLDP, a BGP speaker, MSS clamping in the firewall, a management
  VRF for the agent and SSH, metrics and alerts that reach a person, the journal shipped off the
  machine.
- **Break-glass:** a time-limited shell through the agent, with its own grant, recorded, off by
  default.
- **The desktop, day to day:** time the settings loop on the Framework, then work down what's
  missing each week (mail, Qt theming, the rest), so the first install keeps getting better.
- **Packages and ecosystems:** the long road, throughout.
- **Homes:** `from`, roles and releases (0053). A large part of the whole, after the order above.

## Not planned

- An inventory database in the core. An importer that writes `machines.toml` from one is fine.
- Firmware and BIOS settings in the core. A module command can drive them later.
- A Kubernetes distribution beyond the module set in grapes.
- A separate system for GPU machines: they're a hardware profile with a driver line.

## Open

- How soon aarch64, and on what hardware.
- Where the rules that pick a role live (the fleet repository seems right), and which matches a
  coordinator may accept without a person.
- Drivers only shipped as binaries (some NIC and GPU pieces): how grapes packages them, if at
  all.
- What the first install offers to choose: one desktop to start with, others as they're built.
