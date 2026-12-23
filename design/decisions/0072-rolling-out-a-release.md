# 0072: Rolling out a release

Status: accepted, 2026-12-23.

## Context

Machines that follow signed releases (0066) each take the newest one that passes, on their own
timer. A release can be staged by asking more signatures of some roles than of others, and a boot
that fails falls back by itself. Three things are missing:

- Nobody waits for anybody. A release that boots fine and breaks a service reaches every machine
  that takes it within about an hour of the timer.
- A release that turns out bad can't be stopped, short of deleting it from the branch.
- Only Kubernetes nodes take turns (0060). Three machines running the etcd module by itself can
  restart it at the same time.

`fleet.md` puts the canaries and the times in the signed record, with a halt that can be lifted.
Reading it again with 0066 in place, most of that fits in options, the way staging by signatures
already does.

## Decision

### Some machines go first

```toml
# roles/test.toml
[updates]
soak = "2h"

[agent]
allow = [{ from = "tag:prod", verbs = ["get:release"] }]
```

```toml
# roles/prod.toml
[updates]
after = ["test-1", "test-2", "test-3"]
```

A machine with `soak` runs each release that long before it calls it good, and before it takes the
next one. A machine with `after` takes a release once the machines named there have called it good.
A machine can have both, so test, then staging, then prod is three roles and no new noun.

Both are read from the configuration that runs, as `signed_by` is. Roles can wait for different
machines: storage for a storage machine, the rest for any.

### When a release is good

A machine with `soak` looks each time its upgrade timer runs. The release is good when, for the
whole of `soak`:

- the system the release pins is the one running, so one that waits for a reboot doesn't count;
- no unit has failed, and the checks in `boot.health` pass, run again;
- no module's status says it isn't healthy;
- your own checks pass (below).

A check that fails starts the time over, and the machine may then take the next release at once, as
that may be the repair. So may one where the switch failed or the boot fell back, which marks the
release as failed there. A reboot starts the time over as well.

It keeps the last 50 answers in `soak.json`, by serial and the record's hash. The agent gives
them out as `get:release`, and `wrath status` shows them.

### Asking

A machine with `after` asks over starmole, going through the releases newest first as today. It
takes the first where:

- at least one machine has called it good,
- every other that answers has too, or has called a later one good, and
- more than half of those named answer.

The later ones count because machines look at different times and skip different releases. With
releases more often than `soak`, they might never all run the same one. A machine that has run no
release yet counts as one that doesn't answer.

So one that failed the release, or is still trying it, stops the rest. One that's switched off
doesn't, as long as most are there. With nobody to ask, it waits. `status` says what for:

    waiting: release 1042 is good on test-1, and test-2 has 40 minutes left

`soak` keeps a machine on a release that does well until it's done, so a repository that releases
ten times a day still gets releases through: the others take the newest good one and skip those in
between.

A machine that lies about a release can delay it or let it through early. The release still needs
its signatures, so it can't make anyone run something else.

### Spreading the rest

`updates.over = "6h"` spreads the machines that waited over that time, each at a point worked out
from its name and the serial. The time counts from when the last machine it asked called the
release good. It leaves time to notice what the first machines didn't.

Machines act when their timer runs, so none of this is finer than `updates.automatic`. A fleet
that uses it wants `hourly` or more often, and `release make` says so when it's set to less.

### Checks of your own

`boot.health` knows units, pings and URLs. It can't tell whether storage has caught up since the
last machine went down. A check can:

```toml
[updates.checks.storage]
run = "storage-synced"
within = "30min"
```

`run` is a command, run as root with the new system's programs. It answers as a guard does (0060):
0 to go on, 75 for not yet, anything else for no. What it prints is the reason in `status`:

    waiting: check storage: 2 of 48 volumes are still copying

It's asked in two places:

- Before a machine is disrupted, by the guard that hands out turns. In a cluster that's once the
  node has its turn and before it's drained. One that has to wait gives its turn back, and the
  next node asks the same and waits too. Without a cluster, checks hold back reboots.
- While a release soaks. It's good only if the checks pass too, all of `soak`.

"Not yet" for longer than `within` fails the upgrade, and the next timer tries again. The release
isn't marked as failed for it, as it never ran there. A check that takes more than a minute to
answer counts as "not yet". Checks run many times, so they should only look and change nothing.
`--urgent` doesn't skip them, `--no-guards` does, and the plan lists them.

This isn't a way to run things around an upgrade. What should happen on a machine belongs in a
unit or a module, where the plan shows it.

### Halting

```sh
wrath release halt releases/1042.toml --why "etcd loses its data directory"
ssh-keygen -Y sign -n wrath-halt -f ~/.ssh/id_ed25519 releases/1042.halt
```

A halt is a small signed record beside the release. It names the release by serial and hash, and
says why. Machines pass over a halted release as if it weren't there. Those already running it
stay on it, and say so in `status`.

One signature is enough, from a key in `updates.signed_by` or `updates.halted_by`. The second list
is for people on call and for monitoring: such a key can stop releases and nothing else.

A halt isn't lifted. Whoever wants the release after all makes a new one of the same commit, which
is signed again. Going back is a release of a revert, as before.

### Hurrying

`wrath release make --urgent` puts `urgent = true` in the record. Machines then skip `after`,
`soak` and `over`. They still check signatures and halts, and guards still have their say. It's
in what the signers sign, and `release make` and `release check` say it first.

`wrath apply` by hand doesn't wait either, and says what it passed. It doesn't take a halted
release.

### One quorum member at a time

The core gains nothing for this. A guard (0060) already asks before a restart or a reboot, and
what holds the quorum should hand out the turn. The etcd module gets a guard, with its turn in
etcd itself: a member goes when no other has the turn and all the others are healthy. As with
Kubernetes, a turn doesn't expire.

### Clusters

Within one Kubernetes cluster, name a control plane in `after`, never a worker. A worker can't
take a new minor version before the control planes have it, and they'd be waiting for the worker.
A test cluster that goes first as a whole has no such problem.

`release make` evaluates every machine, so it refuses the mistakes it can see: a name in `after`
that isn't a machine, one without `soak`, one that doesn't allow `get:release`, and machines that
wait for each other in a circle. It also refuses one that takes `soak` or `get:release` from
machines that others still wait for, since those could then never take it.

## In the core, and outside it

Core, about 530 lines: calling a release good and keeping it, with your checks (180), asking and
spreading (150), halts (120), and what `release make`, `release check` and `status` say (80). The
core is already over its budget, so this should come with something going out, or right after it.

grapes: the options `updates.soak`, `updates.after`, `updates.over`, `updates.halted_by` and
`updates.checks`, the guard that asks the checks before a reboot, and the etcd module's guard. The
guard of Kubernetes nodes, in `wrath-kube`, asks them too.

The record keeps its format. A machine with an older wrath ignores `urgent` and doesn't know the
options, so it goes on as today until a release brings it this wrath.

## Order

1. Halts. They're useful by themselves, and smallest.
2. `updates.checks` before a machine is disrupted. It needs nothing else here.
3. `soak` and `get:release`, with the checks.
4. `after` and `--urgent`, with what `release make` refuses.
5. `over`.
6. The etcd module's guard.

`native-rollout`, with five VMs, shows it: a release that breaks a service stops at the first
machines; one that's good reaches the rest; a halt stops a good one partway; one of the first
machines switched off holds nobody up; and a fast series of releases still gets through. A
scenario with three etcd members shows only one restarting at a time. `native-cluster` gets a check
that says "not yet" after the first node, and the rest wait until it passes.

## Rejected

- Canaries and times in the signed record. Every role would share them, and older machines would
  need a new record format. Options do it per role and are signed all the same, as part of the
  configuration.
- A service that watches machines and adds a signature once they're well. It would hold a key that
  signs releases, which `fleet.md` rules out.
- A halt that can be lifted. Then the order of halts and resumes matters, and whoever keeps the
  releases could hide the newest. A new release says the same thing.
- Counting failures among all machines. Each would have to hear from every other. The coordinator
  can watch them all later, and halt with a key of its own.
- A lock service for groups without a lock. Nothing in grapes needs one yet.
- Hooks that run anything before and after an upgrade. They'd be a second way to set up a machine,
  outside the plan.

## Open

- Whether one machine that fails should stop everyone, as here. The other way is to go by most of
  them, which lets a release through that breaks one machine in three.
- Windows for reboots, such as nights only. They fit beside `updates.reboot` and can be decided by
  themselves.
- Machines without starmole can't ask. They can still be staged by signatures.
- A branch host that hides a halt. It can serve the release and leave the halt out, so a halt is
  only as good as the place it's fetched from. A second source would help.

When this is accepted, `fleet.md` gets the parts it changes: the rollout in the record, the halt
that's lifted, and the lock service.
