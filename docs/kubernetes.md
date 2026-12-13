# Kubernetes

A few machines can form a Kubernetes cluster, or one machine can be a small one of its own.
Everything a node runs is a package the lock pins, started by systemd: there's no installer, and
nothing that makes a node a node comes from a registry. An upgrade of Kubernetes shows in
`wrath plan` like any other.

## Say which machines

Each machine in the cluster has the same few options. With
[roles](setting-up.md#several-machines-from-one-configuration), they go in a file the roles share:

```toml
# cluster.toml
[services.kubernetes]
enable = true
version = "1.37"
cluster = "prod"
node_networks = ["10.0.0.0/24"]
control_planes = { cp1 = "10.0.0.1", cp2 = "10.0.0.2", cp3 = "10.0.0.3" }
```

```toml
# roles/control-plane.toml
include = ["common.toml", "cluster.toml"]

[services.kubernetes]
control_plane = true
```

```toml
# roles/worker.toml
include = ["common.toml", "cluster.toml"]
```

`version` is the minor version every node runs. The newest three are there, and patch versions come
with updates of grapes.

`control_planes` names the machines that hold the cluster's state and answer its API, by hostname.
Use one, or three to lose any one of them and go on. Workers aren't listed anywhere, so another
machine with the worker's role is another worker. A machine with a `system.toml` of its own
doesn't need `control_plane`: its hostname is in `control_planes` or it isn't.

`node_networks` is where the nodes' addresses are. It picks which of a machine's addresses its node
uses, and who the firewall lets reach what only nodes talk to.

## Make its keys

A cluster has two secrets. Every node has `kubernetes-node`, which holds what a machine joins with.
`kubernetes-control-plane` holds the keys to the whole cluster, so first say that only the control
planes, and you, can read it. Otherwise it's encrypted to everyone in `system.secret_recipients`,
workers included:

```toml
# roles/control-plane.toml
[secrets.kubernetes-control-plane]
recipients = ["age1...", "ssh-ed25519 AAAA..."]
```

Then make them:

```sh
wrath secret generate --role control-plane
```

They're encrypted next to the configuration like any [secret](setting-up.md#secrets), and nothing
happens to those that are there already. Commit them: reinstalling a machine needs them.

## Start the cluster

Apply the configuration on each machine, in any order, and then make the cluster on one of the
control planes:

```console
$ wrath --host cp1 kube bootstrap
starting the cluster on cp1
the API answers; the other nodes join by themselves
```

That's once in the cluster's life. Until then the machines wait, so two of them never make a
cluster each. From then on a machine joins when it starts: a new one, and one you reinstalled. A
cluster with one control plane starts by itself.

```console
$ wrath --host cp1 kube status
cp1 at 10.0.0.1

etcd
  cp1   https://10.0.0.1:2380   votes
  cp2   https://10.0.0.2:2380   votes
  cp3   https://10.0.0.3:2380   votes

NAME   STATUS   ROLES           AGE   VERSION   ...
cp1    Ready    control-plane   5m    v1.37.4
cp2    Ready    control-plane   4m    v1.37.4
cp3    Ready    control-plane   4m    v1.37.4
w1     Ready    <none>          4m    v1.37.4
```

Each node also says how it is every half minute. `wrath status` shows it, and so does the starmole
console, to a machine whose rule has `get:kubernetes`.

`--host` runs the command on that machine through its agent, for a caller whose rule in
`[agent] allow` has `command:kube status`, or over SSH.

## Use it

```sh
wrath --host cp1 kube kubeconfig > ~/.kube/config
```

The kubeconfig has a certificate in your name that ends in 12 hours (`--hours` gives it up to a
week), so nobody has an admin's keys lying around, and the cluster's audit log says who did what.
Set `endpoint` to a name that leads to the control planes if you have one; otherwise it has the
address of the machine that made it.

## Look after it

Other commands are for now and then, on a control plane:

```sh
wrath --host cp1 kube snapshot       # save the cluster's state, and say where
wrath --host cp1 kube forget cp3     # take out a machine that won't be back
```

Forgetting a machine doesn't take back the keys it had. If it was stolen rather
than broken, the cluster needs new ones, and there's no command for that yet: it means a new
cluster, with its workloads applied again.

A control plane you reinstall needs neither: it finds that it has nothing, drops what the others
remember of it and joins again. Certificates are replaced a month before they end, and encrypting
Secrets where they're stored is always on.

Control planes also save the cluster's state by themselves, once a day, and keep the last seven.
`wrath status` and the console say when that fails. They're in `/var/lib/kubernetes/snapshots`
with the ones you make, which stay until you remove them. Copy them off the machine too:

```toml
[services.kubernetes.snapshots]
when = "00/6:00"   # every six hours
keep = 28

[services.restic.backups.kubernetes]
repository = "s3:https://hel1.your-objectstorage.com/cluster"
paths = ["/var/lib/kubernetes/snapshots"]
password = { secret = "restic-password" }
environment = { secret = "restic-bucket" }
```

[Backups](desktops-and-servers.md#backups) says more about those secrets. The cluster needs a
snapshot when more control planes are gone than it can lose, or when someone deleted what they
shouldn't have. If a control plane is left, take one there first: it needs no others for that.
Then stop what's left of the cluster on every control plane:

```sh
systemctl stop kubernetes && rm -r /var/lib/etcd/member
```

Put the snapshot in its directory on one of them, start the cluster there from it, and
start the others again with `systemctl start kubernetes`:

```sh
wrath --host cp1 kube bootstrap --from 2026-12-13T020000Z
```

A control plane that's off while you do this still has the old cluster, and two of them together
would go on with it. Keep it off the network until you've removed its `/var/lib/etcd/member` too.

What was made since the snapshot is gone. Secrets in it are encrypted with a key from
`kubernetes-control-plane`, so keep that secret as long as the snapshots.

A disk can also change what it was given without a word. With three control planes or more, they
compare their data soon after a start and every two hours, and one that differs from most of them
stops its own etcd while the others go on. `wrath status` says so on that machine. See what's wrong
with its disk, and then have it get the others' data:

```sh
systemctl stop kubernetes && rm -r /var/lib/etcd/member && systemctl start kubernetes
```

## Upgrade it

Nodes upgrade one at a time by themselves, so they can all follow the same repository:

```toml
[updates]
from = "github:you/machines"
automatic = "daily"
reboot = true
```

They look for a new system when their timer says. To have them all look now, and watch how they get
on:

```sh
wrath --host cp1 kube upgrade
```

Stopping that stops nothing, as the nodes do it themselves.

A change that restarts nothing of Kubernetes goes ahead on every node at once. For anything else a
node waits until:

- no other node is upgrading, or, for a worker, fewer than `upgrades.workers` are
- etcd is healthy on the other control planes
- every control plane has the Kubernetes version it would get, if it's a worker

Before a reboot or a new minor version it also moves its pods to other nodes, as far as their
disruption budgets allow, and gives up after 30 minutes. Pods nothing would make again elsewhere
stay. When only Kubernetes' own programs restart, pods go on.

Once the node is ready again it lets pods back, and the next one goes. If it doesn't get ready, the
others wait, so a system that doesn't work stops at the first node. `kube health` says what's wrong
in the whole cluster, and with `--wait` it waits until nothing is, for scripts:

```console
$ wrath --host cp1 kube health
w1 isn't ready: Kubelet stopped posting node status.
w1 is upgrading, since 2026-12-13 10:24 UTC
```

Repair the node and the others go on by themselves. To go on without it, take its turn from it with
`wrath --host cp1 kube upgrade --resume`. When several have their turn, that takes it from those
that failed, or from the one you name after it.

With many workers, let several go at once:

```toml
[services.kubernetes]
upgrades = { workers = 5, failed = 1 }
```

Here five workers upgrade at a time, and the rest go on when one of them fails. That one counts
among the five until it's well. When a second fails, no more begin. A worker has failed when it
isn't well 15 minutes after its upgrade, or still has its turn after an hour and a half. Control
planes always go one at a time, with no worker beside them.

`wrath apply` by hand waits the same way, and `--no-guards` doesn't, for a cluster that's down
anyway. Nodes you reboot by hand ask nobody, so do those one at a time after `kubectl drain`.

### To a newer Kubernetes

Change `version` everywhere at once, and say which version to go on acting as:

```toml
[services.kubernetes]
version = "1.37"
behave_as = "1.36"
```

Control planes then run 1.37 and act as 1.36: nothing new is stored, and kubelets stay at 1.36. If
something doesn't work, put `version = "1.36"` back and take `behave_as` out, and the cluster is
where it was, with what was made since. `kube health` says so as long as it can:

```console
$ wrath --host cp1 kube health
the cluster is well
4 nodes run Kubernetes v1.36.8
control planes are on 1.37 and can go back to 1.36, until `behave_as` is taken out
```

Once you're happy with it, take `behave_as` out. Control planes go first, and workers wait for them
and then get their new kubelets. From then on there's no going back, and an upgrade that tries is
refused. Without `behave_as` from the start, all of that is one step.

It goes up one minor version at a time. A rollback isn't checked, so don't roll a control plane back
past a minor version the cluster acts as. Before the first control plane runs a new minor version it
saves the cluster's state as `before-1.37`, and before the first one acts as it, as
`before-acting-as-1.37`.

## What pods may do

Pods may be privileged, which networks such as Cilium and many kinds of storage need. A privileged
pod can do anything on its node, so say which namespaces may have them. This keeps a namespace to
pods that can't:

```sh
kubectl label namespace web pod-security.kubernetes.io/enforce=restricted
```

## The network between pods

`network = "flannel"`, the default, carries pods' packets between nodes in VXLAN. On a network that
isn't yours, `tunnel = "wireguard"` encrypts them. `network = "none"` leaves it out, along with
kube-proxy, for one you install in the cluster, such as Cilium.

On each node, DNS for pods and the way to the API are local: a node finds a control plane that
answers by itself, so the cluster needs no load balancer or shared address.

`wrath options services.kubernetes` lists the rest, such as labels, the kubelet's own settings and
the address ranges.
