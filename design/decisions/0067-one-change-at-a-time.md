# 0067: One change to a machine at a time

Status: accepted, 2026-12-17.

## Context

Several things change what a machine runs: `apply`, `try`, `rollback` and `keep` by hand, the
upgrade timer (`apply --automatic`), the agent's operations for another machine's caller, and
`apply --watch`, which tries each save until it's kept. Each of them plans first, against the
system running when it started, and then switches.

What serializes them today is the lock in `/wrath/system/lock`, taken around changing the
generations, so two switches never take the same number and `clean` never runs in the middle of
one. It's taken late and waited for. So a `sudo wrath apply` next to a running `apply --watch`
planned against what the watch was about to replace, and showed a fetch that didn't happen. The
timer can fire in the middle of a watch's trial and make a generation of a system the watch then
switches back from. A second command waiting on the first one's lock gives no sign of what it
waits for until the first one is done.

Kubernetes has its own lock, `/run/kubernetes.lock`, around the node's membership record (0064).
Its upgrade turns run inside the automatic upgrade, through guards, so they're already under
whatever the upgrade holds.

Guards are general already: any module declares `ctx.guard`, and Kubernetes is the first to.
Reloads and the units a switch restarts are both the switch's activation. Neither needs a new
concept.

## Decision

### The apply lock

`/run/wrath/apply.lock`, an `flock` on a file holding who has it: the user, the command line and
the pid, as `john: wrath apply --watch (pid 4182)`.

- `apply`, `try`, `rollback`, `keep` and `apply --automatic` take it before they evaluate or plan,
  and let it go once the switch is done or they stop.
- `apply --watch` takes it for its whole run, since everything between two saves is its trial.
- The agent's operations run wrath, which takes it in the operation's unit.
- `plan`, `status`, `history`, `check` and `build` take nothing. A plan made next to a change
  says the lock is held and by whom, since what it compares with is about to move.

A second command that changes the machine doesn't wait. It stops at once with the holder:

```text
error: john: wrath apply --watch (pid 4182) is changing this machine
help: stop it, or wait for it to finish, then run this again
```

An automatic upgrade that finds the lock held exits with 75, as when a guard says not yet, so
its unit tries again in two minutes and the outcome says what it waited for. Logins don't show
it.

The lock lives in `/run`, so a reboot drops it, and `flock` drops it when the holder dies. A
holder that's stuck is stopped like any process; nothing has to clean up after it.

`/wrath/system/lock` stays, as the inner lock between switches and `clean`, which doesn't take
the apply lock and doesn't need to: it only has to keep out of a switch's way.

### Kubernetes

`/run/kubernetes.lock` keeps guarding the membership record only. Joining, leaving and the
other module commands change runtime state outside generations, and a switch may run beside
them; they already take the record's lock before writing it.

## In the core, and outside it

Core, about 150 lines: the lock and its message (60), taking it in the commands that change the
machine and in `--watch` (60), the plan's note and the automatic upgrade's wait (30). grapes:
nothing.

## Order

1. The lock, with unit tests for the holder's line and refusing at once.
2. Taking it in each command, and `native-switch` checking that `apply` next to `apply --watch`
   refuses, naming the watch, and that the timer waits through a watch and applies after it.

## Rejected

- Waiting for the lock. A command that waits behind a watch could wait for hours, and says
  nothing useful while it does.
- One lock for everything, Kubernetes' record included. A membership change and a switch don't
  get in each other's way, and holding one across the other would turn a join into a wait for
  an upgrade.
- Taking the lock in the agent rather than in wrath. Each operation is a wrath run in a unit of
  its own; taking it there covers the agent and the command line the same way.

## Built so far

- The lock, taken by `apply` (`--watch` and `--automatic` included), `try`, `rollback` and `keep`
  run as root on the machine; homes aren't covered. `plan` notes a holder. `native-follow` holds
  the lock with `flock` and checks that `apply` stops naming the holder, `plan` says so, and an
  automatic upgrade exits 75 and is kept as waiting.
