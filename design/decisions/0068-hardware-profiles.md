# 0068: Hardware profiles

Status: accepted, 2026-12-18. Amended the same day: install makes a profile from the inventory
when the configuration names none, in place of picking one (see Install makes a profile).

## Context

A machine's configuration mixes two things: what the machine is and what it does. The kernel, its
arguments, firmware, microcode, the GPU driver, which interface is the uplink and the quirks a
model needs belong to the hardware. Services, users, Kubernetes and the desktop belong to the
role. Today both are written in the same files, so the Framework's configuration carries its
hardware, and a worker role assumes the servers it runs on all look alike.

0008 rejected choosing profiles by hardware while evaluating ("this profile when there's an NVIDIA
GPU"), because machines with the same role could then run different systems without anything
saying so. That still holds. What's missing is a way to say which hardware a machine is, in the
configuration, where it's planned and locked like everything else.

The inventory (roadmap step 2) reports everything a machine can tell about itself. Profiles are
what it's for: checking that a machine is the hardware it's said to be, and proposing which
hardware a new machine is.

## Decision

### A profile is a file of options

A profile is a TOML file in the configuration's `hardware/` directory. It sets options like any
other file, mostly under `hardware`, `kernel` and `boot`, and says which machines it fits:

```toml
# hardware/gpu-server.toml
include = ["hardware/amd-server.toml"]

[matches]
cpus = { vendor = "amd" }
gpus = { vendor = "nvidia", memory_gb = { at_least = 80 } }

[kernel]
package = "linux@6.12"
module_packages = ["nvidia-driver"]

[hardware]
microcode = "amd"
interfaces.uplink = { path = "pci-0000:41:00.0" }
```

No new kind of file and no new language: it's an include with a `[matches]` table. A profile can
include another, so a GPU server builds on a plain server, and a machine names exactly one.

### A machine names its profile

Beside its role, in `machines.toml`:

```toml
w-gpu-03 = { role = "gpu-worker", hardware = "gpu-server" }
```

Or in a configuration with one machine:

```toml
# system.toml
hardware = "framework-desktop"
```

A role with machines on two kinds of hardware is built once per profile it's paired with. One lock
still covers all of them. Machines that aren't listed get their profile at install, recorded with
their role in the machine's own record, as roles are today (0008).

### Role and profile set different things

Options merge as they do for any two files. Lists and sets add up, so a role can add a module
package to the profile's. Two different values for the same setting are an error naming both
lines. Neither one wins.

A profile may only set options that modules mark as hardware options, which today are those
under `hardware`, `kernel` and `boot`. Anything else is an error at `check` that names the line,
so a profile can't quietly start a service.

### Matching uses the inventory

`[matches]` holds conditions on the inventory's fields, written as requirements and disk
selections already are. A plain value is required as it is, `within` takes a list and `at_least`
takes an amount. On a list such as `gpus` or `disks`, a condition holds when one of the items
fits it, and `count` says how many have to:

Only fields that say what the hardware is can be matched: makes, models, kinds, sizes and
counts. Fields that change on their own, such as a disk's health, a link's state or a
temperature, can't, and `check` says so.

```toml
[matches]
system.model = { within = ["Laptop 13 (AMD Ryzen 7040Series)", "Laptop 13 (AMD Ryzen AI 300)"] }
disks = { kind = "nvme", count = { at_least = 3 } }
```

A role's `[machine.requires]` uses the same fields and checks, so a role can say what it needs
without naming any hardware. Today's facts (`arch`, `cpu.count`, `gpu`, `memory_gb`) become
fields of the inventory under the same rules.

### When the inventory is read

Never while evaluating. The build depends on the profile named in the configuration and on
nothing the machine detects.

- `wrath install` checks the machine against the profile the configuration names, or makes one
  when it names none (see Install makes a profile).
- `apply`, `try` and the upgrade timer check the machine against its profile before switching,
  as they check requirements. A machine that no longer fits (a disk swapped for another kind, a
  missing GPU) is refused, with the condition and what the inventory said. `--ignore-hardware`
  switches anyway, for the time it takes to fix the profile.
- `wrath plan` says when the machine doesn't fit, beside what it would change.

### Install makes a profile

A profile for every model doesn't scale, and an installer has to work on any machine. When the
configuration names no hardware, install makes a profile from the inventory: it includes every
profile in grapes whose `[matches]` the machine fits, and matches the machine's make, model and
CPU make. Grapes' profiles are small and about parts (`amd-cpu`, `intel-gpu`, `nvidia-gpu`,
`wifi`, `qemu`), so they combine. Install builds with the made profile, copies it to the machine
with the configuration and records it there, and asks for it to be committed. A profile with no
`[matches]` fits anything, so it's never included this way. `wrath status --inventory --profile`
makes the same file for a machine that was installed without one.

This still keeps the rule above: the profile is made once, written down, and the build depends on
the file. Nothing is chosen while evaluating.

Curated profiles of whole models stay for quirks that parts can't express.

### Interfaces by role

`hardware.interfaces` names interfaces by their PCI path, or by address for a single machine. The
names are written as link files, so `uplink` is the same port on every machine with that profile.
Roles and network options refer to `uplink` and never to `enp65s0f0`. An address on one machine
is a machine value, never part of a profile.

### Where profiles come from

A configuration's own `hardware/` first. Grapes ships profiles for hardware many people have, such
as common CPUs, GPUs and wifi, and the test VM, and a configuration names one of those as
`grapes:amd-cpu`. A plain name is always the configuration's own file, so it's
clear which one a machine gets. Copying one into `hardware/` and changing it is how to depart from
it.

### What the Framework's configuration loses

Its kernel line, firmware, microcode, kernel arguments and quirks move to a profile in its own
`hardware/`, which includes grapes' `amd-cpu`, `amd-gpu` and `wifi`. Its configuration keeps the
desktop, the user and their programs, and names the profile.

## Rejected

- Choosing the profile from the inventory while evaluating. Rejected in 0008 for the same reason:
  the system would depend on the machine and not on what's written.
- Several profiles listed per machine, in order. Includes already compose, and an order of
  overrides is harder to read than one file that includes another.
- Profiles as Starlark modules. A module declares options and renders them; a profile only sets
  them. Most profiles are a dozen lines of settings.
- A profile that can set anything. Then it's a second role, and the split stops meaning
  anything.

## Open

- How a module marks an option as a hardware option.
- How a profile pins firmware versions and BIOS settings, once a module command can drive them.
