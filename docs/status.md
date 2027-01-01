# Status and security

wrath is early, and it's a small project. This page says what has been tested and where, what can
still change under you, and how security fixes reach a machine, so you can judge what to use it for.

## What's been tested

On real hardware: one Framework desktop, in daily use, with encrypted disks the TPM unlocks. It
upgrades itself from a repository.

In VMs, by scenarios that boot real systems and do what a person would:

- Installing: from a stick, over the network, over SSH and through starmole, with btrfs and ZFS, the
  TPM, recovery and Secure Boot.
- Switching, rolling back, and falling back from a generation that doesn't boot.
- Kubernetes with up to three control planes and two workers: making a cluster, joining, upgrades
  and going back, restoring, and faults on purpose, such as power cuts, a split network, a full disk
  and wrong clocks. A cluster of four nodes passes Kubernetes' own conformance tests.
- Signed releases that roll out to some machines before others.

A change to wrath runs its unit tests and its modules' tests on GitHub. The scenarios take hours and
KVM, so they're run by hand, the ones a change touches.

No cluster has run on real machines yet, and nothing larger than the above has been tried. Try it on
machines you can install again, and keep backups somewhere else.

## What can change

There are no numbered releases and no promise that things stay as they are. Options, the lock's
format and what modules can call all change now and then. Your lock pins both wrath and grapes, so
nothing moves until you run `wrath update`. After that, `wrath check` points at what your
configuration has to change, and `wrath plan` shows what would change on the machine, before
anything does. `wrath rollback` goes back to the system you had.

x86_64 is the only architecture.

## Security fixes

Packages come from grapes, at the version your lock pins. A fix reaches a machine when grapes has
it, you run `wrath update grapes`, and the machine applies the result. Machines that
[follow a repository](setting-up.md#upgrading-from-a-repository) do that last part by themselves
once you push the lock.

What isn't there yet:

- Nobody watches for vulnerabilities in every package, and there are no advisories. Packages are
  updated by hand, with no promise of how fast, and some are behind their newest fixes. Check the
  ones you put on a network: `wrath search NAME` says which version you'd get.
- There's no long-term branch that only gets fixes. New versions come with them.

If you need a fix before grapes has it, change the version in a checkout of
[grapes](https://github.com/wrath-os/grapes) and point your configuration at that. See
[Recipes and styles](recipes.md).

## What you trust

- **The public cache.** A machine runs what the cache's key signed, without building it. The key is
  built into wrath, and what's fetched is checked against the signature, so whoever serves the files
  can't change them. Whoever has the key can. To trust your own builds instead,
  [run a cache of your own](how-it-works.md#a-binary-cache), or turn it off and build everything.
- **The configuration's repository**, for a machine that follows one. Whoever can push to it has
  root on the machine, unless it takes only
  [signed releases](setting-up.md#signed-releases).
- **Whoever you give `push` or `*`** in
  [`[agent] allow`](installing.md#managing-it-from-somewhere-else), which is root too.

If the public cache goes away, machines keep running, and packages build from source, which takes
hours the first time. Sources come from where each project publishes them. For a fleet, keep a cache
of your own.

## Reporting a vulnerability

Please don't open an issue for it. Use
[Report a vulnerability](https://github.com/wrath-os/wrath/security/advisories/new) on GitHub, which
only the maintainers see, for grapes too.
