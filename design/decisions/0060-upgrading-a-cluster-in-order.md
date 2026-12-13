# 0060: Upgrading a cluster in order

Status: accepted, 2026-12-13.

## Context

Machines that follow a repository upgrade on their own timers and know nothing of each other.
In a Kubernetes cluster that goes wrong in three ways:

- Two of three control planes restart at once and etcd loses its majority. The module refuses
  `updates.automatic` on clusters with several control planes because of this (0059).
- Kubernetes comes with the system, so a worker can get a newer one than the control planes have.
  A kubelet must not be newer than any API server it may talk to, API servers must be within one
  minor version of each other, and no minor may be skipped.
- Nothing moves pods away before a reboot, or before a kubelet goes up a minor version, which
  Kubernetes requires.

design/fleet.md has guards, locks and `wrath kube upgrade` for this, and nothing of them is built.

Others do it in one of two ways. A central service goes through the nodes one by one, checks etcd
and the node after each, and stops when one fails. Or the node itself drains, refuses when etcd
would lose its majority, and leaves the order across nodes to whoever runs the upgrade.

## Decision

Nodes upgrade themselves, as any machine does, and the cluster holds whose turn it is. No machine
logs in to another. A controller with root on every node would be the best thing in the cluster to
break into, and it would have to upgrade the machine it runs on.

### Guards, in the core

A module can have a say before and after a change that disrupts what it runs:

```python
ctx.guard(
    ["kubelet.service", "containerd.service", "etcd.service", "kube-apiserver.service"],
    before = "kube before-upgrade",
    after = "kube after-upgrade",
)
```

`before` and `after` are module commands (0043). wrath runs `before` when a switch would stop or
restart one of `units`, and before a reboot it does itself. Other changes ask nobody: a new package
on every node at once is fine.

`before` gets the units, whether it's for a reboot, and the new system's path, and answers by how
it exits:

| Exit | Means | wrath |
|---|---|---|
| 0 | Go on | Switches or reboots |
| 75 | Not yet, and it prints why | Changes nothing; an automatic upgrade retries in two minutes |
| Other | No, and it prints why | Changes nothing, and the upgrade has failed |

The new system's guard runs, as it knows what it needs. The reason shows in `wrath status`:
"waiting: cp2 is upgrading".

`after` runs once the switch is done. After a reboot a unit of the module's own does what's left,
so the core keeps no record of guards. When a guard says yes and a later one doesn't, the first
one's `after` runs too. Rollbacks, and tries that end, ask nobody. `wrath apply` by hand runs
guards too, and waits with the reason on screen. `--no-guards` is for a cluster that's already
down.

### Reboots

`updates.switch = "auto"` leaves a change that needs a reboot for the next one, and nothing reboots
the machine. `updates.reboot = true` adds that: the machine reboots for a system that waits for it,
guards first, before it's made the system booted next. A system that didn't boot isn't applied
automatically again, or the machine would reboot into it every day. It's off by default and has
nothing to do with Kubernetes. A time window for it can come later.

### The turn

A ConfigMap in `kube-system` says which node is upgrading. Nodes change it with their own
credentials, which Kubernetes doesn't let near a Lease outside `kube-node-lease`. One node at a
time, control planes and workers alike. It has no expiry: a node that doesn't come back keeps its
turn, and the rollout stops there.

`kube before-upgrade` goes through these in order, and waits or refuses at the first that fails:

1. The new Kubernetes is the same version as the cluster's or one minor up. Two up is refused, with
   the version to go to first. So is a minor down.
2. On a worker, every control plane already runs at least the Kubernetes this node would get.
3. No other node has a turn, or for a worker, no more than it may go beside. Then this node takes
   one.
4. On a control plane, every other etcd member is healthy, so they're a majority without this one.
   Its own may be broken, since the upgrade can be what fixes it.
5. For a reboot or a new minor version, the node is cordoned and drained. Pod disruption budgets
   are respected. One that can't be met within 30 minutes fails the upgrade and says which.

The first control plane to take a new minor version saves a snapshot before it goes on.

`kube after-upgrade` waits until the node is ready, its units are up and, on a control plane, etcd
has all its members again. Then it lets pods back, unless someone had cordoned the node before,
and gives up the turn. If that takes more than 15 minutes it fails, keeps the turn and says so
where failed upgrades are shown.

With this, the module accepts `updates.automatic` on clusters with several control planes.

### What a person runs

```sh
wrath --host cp1 kube health           # is the whole cluster well, for people and scripts
wrath --host cp1 kube upgrade          # every node checks for a new system now; shows progress
wrath --host cp1 kube upgrade --resume # take the turn from a node that's stuck
```

`kube upgrade` writes in the cluster that someone asked. Nodes look there as they report their
state, every 30 seconds, and start the upgrade their timer would have. So it can only make them do
earlier what they'd do anyway, and stopping the command stops nothing.

### Which Kubernetes

`services.kubernetes.version = "1.37"` picks the minor version, and grapes carries the newest
three. Patch versions come with grapes. Without the option it's the newest grapes has, so an
update of grapes could bring a minor version nobody asked for. A cluster with several nodes
therefore has to say.

## What has to change first

- Kubelets and kube-proxy on control planes go through haproxy to any API server. While control
  planes are upgraded, the first one's new kubelet would reach an older API server. They should use
  their own machine's.
- Nodes need access to the ConfigMap with the turn. A worker someone broke into could then hold the
  turn, which delays upgrades and gives it nothing else. Workers get no more than that: each drains
  itself with its own credentials, which reach only its own pods.

## In the core, and in grapes

Core: `ctx.guard`, running guards around a switch and after a boot, the waiting outcome and
`updates.reboot`. About 300 lines. The rest is scripts and options in the Kubernetes module. A
replicated database could use the same guards with a lock of its own.

## Order

1. Guards and `updates.reboot`, tested with a made-up module in a VM.
2. Control planes' kubelets on their own API server. The turn, the checks and draining.
3. `kube health` and `kube upgrade`.
4. `services.kubernetes.version`, with a second minor version in grapes.

`scenarios/native-cluster.toml` grows with it: all four machines upgrade at once from a new
configuration while the test checks that the API always answers and a workload stays up; one node
fails to come back, and the rest wait.

## Rejected

- A controller in the cluster, or on a control plane, that upgrades the others: above.
- A coordinator outside the cluster. A cluster should upgrade safely without one. When there is one
  it can ask for upgrades and show them, as `kube upgrade` does.
- A lease that expires. The node that's broken is the reason to stop.

## Open

- A boot that falls back to the older generation (0045) after the whole cluster moved up a minor
  version would start an API server older than what etcd holds. That needs fleet.md's floors.
- Large clusters, below.
- A plain `reboot` asks no guard. The kubelet tells pods to stop, and etcd isn't checked.

## Large clusters

Nobody has one yet, and only the first of these is built. The rest is written down so that what is
built leaves room for thousands of nodes.

- Control planes always go one at a time, alone. `upgrades.workers` says how many workers go at once
  and `upgrades.failed` how many of those may have failed before the rest wait. One and none stay
  the default. Each node's turn is an entry of its own in the ConfigMap. A share of a pool instead
  of a number can come later.
- With many nodes asking, one ConfigMap is a place to queue. A small controller in the cluster can
  hand out the turns instead, by pool and zone. It only says who may go: nodes upgrade themselves
  as now, so it has no access to any machine, and when it's gone upgrades wait and nothing else
  does. So a node should only ever ask for its turn and give it up, and not depend on how that's
  decided.
- A node should cost the API little when nothing changes. Its report every 30 seconds reads a
  ConfigMap, which has to become a watch or a slower look.
- Machines alike in all but name and address should share one evaluation and one build, and many
  fetching at once need caches near them.
- etcd doesn't get faster with more members. A large cluster needs it on machines of its own, so
  holding the state and answering the API have to be possible apart.
- The default pod network is for small clusters. Larger ones bring their own.

Databases and replicated disks stay at a handful of members, or grow as many such groups, so one at
a time is enough for them.
