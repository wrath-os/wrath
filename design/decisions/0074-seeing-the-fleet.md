# 0074: Seeing the fleet: one place that asks every machine

Status: accepted, 2026-12-24. Steps 1 to 4 are built.

## Context

Everything about a machine can be asked of that machine: `wrath status` and `--host`, the agent's
verbs, its page in the starmole console. Nobody can say how all of them are. To find the one that
fell back last night, or the three still waiting for a release, you ask each in turn. And a machine
that's off can't report that it's off: `notify` runs on the machine it's about.

`fleet.md` gives this to the coordinator, a service that also collects signatures, serves releases,
makes invites and runs provider jobs. That's a lot to build before anyone sees a list. This is the
first part of it, and it only reads.

## Decision

### A command that needs no service

`wrath machines`, with nothing after it, asks every machine at once and prints a line for each:

```console
$ wrath machines
n1      node   release 1042  well
n2      node   release 1041  waits: test-1 has 40 minutes left before it's good
n3      node   release 1041  not well: etcd.service failed
gpu-1   gpu    release 1042  needs a reboot
gpu-2   gpu    silent, last seen 3 hours ago
gpu-3   gpu    never joined

cluster lab: well, 3 of 3 control planes up, n1 leads
```

It goes over the machines in `machines.toml`, in the file's order, through starmole or SSH as
`--host` does, as you. Without a configuration it asks the ones starmole knows. They're asked at
once, so one that's off costs a few seconds however many there are. `--json` gives the same as data.

A cluster's line comes from what its nodes say of it (`get:kubernetes`), so it needs no kubeconfig
and is there when the API server isn't. `wrath status` stays about one machine.

What a machine should run and what it does run are kept apart, and a difference always has its
reason beside it: it waits for `test-1`, it stopped because etcd isn't well, nothing answers.

### A service that remembers

`wrath-fleet` asks the same questions on a timer, by running `wrath machines --json`, keeps what
changed in SQLite, and serves a page. `wrath fleet status` and `wrath fleet changes` say the same.
It's a program of its own like `wrath-kube`, with a package and a module in grapes:

```toml
# On the machine that keeps watch.
[services.fleet]
enable = true
viewers = ["group:admins"]
```

```toml
# common.toml: every machine lets it read.
[agent]
allow = [{ from = "name:watch", verbs = ["status", "get:release", "get:kubernetes"] }]
```

- **It asks, machines don't report.** Machines need no new service, no address to report to and no
  credential, and each still decides what it tells. It takes the names from starmole, which also
  knows when each was last seen, and asks every 30 seconds, 16 at a time, since starmole lets a
  user have 32 connections and each machine can take two. It only goes through starmole, so it has
  no SSH key.
- **It keeps changes, not samples:** a machine took a release, stopped being well, went silent, came
  back, started again. That's a row now and then for each machine, kept for 90 days. Metrics are for
  a metrics system.
- **The page** has the machines, worst first, filtered by starmole tag and by what's wrong; each
  release with who runs it, who waits and why, and who failed it; each cluster with its nodes; and
  what happened lately. A machine's page has its own history.
- **Where you see it:** it's a block in the starmole console, and `starmole open watch/wrath-fleet
  --port 8000` gives the same page in any browser, since the console isn't released.
- **It tells someone** when a machine goes silent or isn't well for a while, through the same
  places `notify.to` lists. That's the one thing no machine can say about itself. It says so once,
  ten minutes in, with what else is still wrong, and once when it's over. Forty machines going
  silent together are one message, which says when it may be the watcher's own network. A webhook
  that can't be reached is tried again for an hour or so. Nobody is told that the watcher itself
  is off, which takes something outside the fleet.

### What the machines have to say

`status --json` lacks two things the printed one knows: which release runs and what the next one
waits for, and which units failed. Both become fields, so the watcher doesn't need `units`, which
also gives out log lines. A machine on an older wrath shows without them.

### What it can and can't do

It has reading grants and nothing else, so whoever takes it over can lie about the fleet and read
what `status` says. They can't change a machine. It holds no key that signs, and nothing depends on
it: machines follow releases, take turns and stop on a bad one without it. If its disk is lost, the
present is back within a minute and the history is gone.

On its own machine, starmole lets its user open the machines' `wrath` service and nothing else
(`[daemon.open]`, from starmole 0.4.2).

Whoever may open the page sees every machine's line, also machines that wouldn't answer them
directly. The module says so where `viewers` is set. Logs, plans and hardware stay with each
machine's own page.

## Size

`wrath machines` and the new fields came to about 450 lines in the core. `wrath-fleet` is its own
crate, about 500 lines and as many for the page, with SQLite, which the builder uses already. Only
the command knows the questions and what counts as "well", so it and the page never disagree.

## Order

1. The fields in `status --json`, and `wrath machines`. Done when a scenario with one machine well,
   one with a failed unit, one off and one never joined prints those four lines.
2. `wrath-fleet` without a page: asking, SQLite, `--json`. Done when a release that fails on the
   machine that goes first shows as such, with the others waiting, and a machine that's switched off
   and on again leaves two rows.
3. The page and the block. Done when a viewer sees it through starmole and another caller doesn't.
4. Telling someone about silence. Done when a machine is switched off and one message arrives.
5. Being told as it happens: `watch` in the agent, below. Before acting from the page, where you
   want to see a reboot or an upgrade go by.

### Being told as it happens

Asking every 30 seconds shows a change up to that much later, and silence after about a minute. It
also asks every machine again when nothing happened. So the agent gets a verb, `watch`: the watcher
opens one stream to each machine and gets what it says now, then a line whenever that changes, and a
heartbeat between. A stream that breaks is a machine to ask again, and one that stays broken is
silent, as now.

It's still the watcher that calls. A machine needs no address to report to and decides who may
`watch` it, and a watcher that restarts opens its streams a few at a time, where machines that
report would all come back at once. A machine whose wrath doesn't know the verb is asked as before.
The history and the page stay as they are.

That works up to about 25 machines as starmole is: a local user may hold 32 connections to its
daemon, and a stream is one for as long as it's open. A bigger fleet needs a higher limit for the
watcher alone, where `[daemon.open]` lets it in, and one process for all the streams instead of one
each. Neither costs much else, since starmole keeps its connection to a machine it has asked anyway.
A stream ends at once when a machine stops or reboots, and within half a minute when it loses power,
so the heartbeat only has to notice an agent that hangs, and once a minute will do. Not decided yet:
what tells the agent something changed.

## What comes after

Central control builds on this without giving the centre power over the machines. What lasts (a new
machine, a bigger cluster, an approved release) is a change the page prepares and a person signs.
What happens once (a reboot, another try) is passed on as the person asking, and the machine
decides. Each part gets a decision of its own, accepting machines and acting from the page first:

- **Acting from the page.** The page sends you to the machine's own page for one machine. For many
  (`follow`, `reboot`), your own machine has to be the one asking, so each machine goes on deciding
  what you may do. That needs a way for a block to hand a request to the console.
- **Approvals.** Signatures on releases collected in one place, which never signs one itself.
- **Accepting machines.** The pending ones on the page, with a role proposed from their hardware, as
  a change to the repository.
- **Network boot and addresses.** Separate services that show up on the same page.

## Rejected

- **Heartbeats from each machine**, as `fleet.md` has it. They'd scale further, but every machine
  would need to know where to send them, and a service would have to believe them. Asking uses
  what's there. At 1000 machines it's about 33 questions a second, which has to be measured, and the
  time between them can grow.
- **Prometheus and Grafana.** They're good at numbers, and a fleet should have them too. "Waits for
  test-1" and "fell back to generation 41" aren't numbers.
- **A Kubernetes operator or a pod.** It has to work when the cluster doesn't, and for fleets that
  have none.
- **Doing it all in the console,** which shows every machine's own page already. It runs while your
  browser does, so it remembers nothing and tells no one.

## Open

- Whether the service should read the repository too, to show machines that never joined. The
  command does, from your checkout.
- Two watchers, for a fleet that wants one per site: each would keep its own history.
- The name. `services.fleet` reads well, and "coordinator" fits only once it does more than look.
