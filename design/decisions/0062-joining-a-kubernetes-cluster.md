# 0062: Joining a Kubernetes cluster

Status: accepted, 2026-12-14; being built. The file for a cluster and serving certificates are left.

## Context

0061 says which cluster a machine is in is an assignment, given while it runs. The trial with etcd
worked: machines with one configuration became a cluster, a fourth joined and one left, with
nothing evaluated. This does the same for Kubernetes, which has more to settle:

- Every node has one shared token to join with (0059). Whoever reads it can join under any name,
  now or in a year.
- Kubelets sign their own serving certificates, so the API server can't tell whom it reaches.
- The cluster's keys are secrets in the repository, so they have to exist before the cluster does.

## Decision

### Who decides what

| | Decided in |
|---|---|
| Kubernetes' version, kubelet settings, address ranges, the pod network | The configuration, in git |
| Which cluster and which part, later the node's labels too | An assignment |
| Whose turn it is to upgrade | The cluster (0060) |
| Making a cluster, restoring one, taking out a control plane | A person, each time |

Address ranges and the pod network stay in the configuration, although 0061 has them given when a
cluster is made. Units and firewall rules are made from them, and they have defaults that most
clusters can share. Joining compares them and refuses a machine whose ranges differ.

A configuration that sets `cluster` and `control_planes` works as it does today, and its machines
can't be assigned. One that sets neither waits to be.

Whether a machine can be a control plane stays in its configuration too, as `control_plane = true`.
The trial gave the part with the cluster. But a control plane needs other disks, ports and programs,
and this way no mistake in a call can hand the cluster's keys to a machine meant for pods.

### Three calls

Joining takes three module commands, as in the trial. The person's `wrath` makes each call, so no
machine has to reach another one's agent, and none gets rights on another.

| Call | On | Does |
|---|---|---|
| `kube request` | The machine joining | Makes its keys, and prints its name, address, versions, ranges and what it wants signed |
| `kube admit REQUEST` | A control plane | Checks it, signs for that one name, and writes the machine down |
| `kube join ANSWER` | The machine joining | Keeps the answer as its assignment, and starts |

`admit` refuses a name the cluster has already, another version than the cluster can take, and
ranges that differ. For a control plane the answer also holds the cluster's keys, encrypted to a
key the request came with. Private keys never leave the machine that made them.

Admitting a worker and admitting a control plane are two grants, as the second gives away the
cluster: `command:kube admit` and `command:kube admit-control-plane`.

### A node is who it was admitted as

- There's no shared token. A machine gets a certificate for its own name, and Kubernetes then keeps
  it to its own node and pods.
- The cluster writes down what it admitted: the name, address, part and the machine's host key, in
  the ConfigMap `kube-system/wrath-machines`, which nodes can't read or change.
- Node certificates last 30 days and renew themselves. Control planes approve a renewal only when a
  node asks for its own name, and the machine hasn't been taken out.
- A machine that was off for longer is admitted again by a person.
- Serving certificates come later. Until the cluster signs those too, the API server still can't
  tell whom it reaches.

Kubernetes can't revoke a certificate. A machine that's been taken out keeps one that's good for up
to 30 days. `kube forget` moves it to a list of those that are gone, its renewals are refused, and
an admission policy keeps it from adding its node again.

One gap is left. Once another machine is admitted under the same name, the name isn't gone any
more, and the old machine's certificate works for that node until it ends. After a theft, give the
replacement a new name.

### The reinstalled machine

It has lost its assignment and kept its host key. It waits, and shows up as a machine in no cluster.
Adding it again needs nothing special when its host key is the one written down. With another
key it's another machine under an old name, and needs `--replace`.

### Where starmole comes in

It carries the calls and says which machine answers, so a request is from the machine the person
named. SSH with a known host key says the same. The cluster itself knows nothing of starmole: what
it keeps is the host key, and a node that has joined needs neither to go on.

### Making a cluster, and its keys

`kube create NAME --keys-for KEY` makes the keys on the first control plane. Snapshots are no good
without them, so it makes nothing unless it's told who keeps a copy: that's encrypted to the age or
SSH keys named, and `wrath cluster create` writes it where it's run. `kube bootstrap` then starts
the cluster, as it does for one that's declared.

### A file, for those who want one

```toml
# clusters/prod.toml
[cluster]
name = "prod"
kind = "kubernetes"
control_planes = ["cp1", "cp2", "cp3"]
workers = ["w1", "w2"]

[labels.w1]
disk = "nvme"
```

```console
$ wrath cluster apply clusters/prod.toml
prod has cp1, cp2, cp3 and w1
  add w2 as a worker
  w9 is in prod and not in the file; `wrath cluster remove prod w9` takes it out
go on? [y/N]
```

- It compares the file with what the machines say when it runs. Nothing is kept between runs that
  could be out of date.
- A line that's gone takes nothing out. Removing is a command of its own.
- It has no versions. Those are in the machines' configurations, and a file that names one gets an
  error saying so.
- Only a person or CI applies it. Machines never read it.

### Commands

`wrath cluster create|add|remove|status`, and later `apply`, as in 0061. `login` and `kubeconfig`
are for using it (0063). They only make the calls above, so a
control plane for many machines can make the same ones later. Nothing listens on a new port:
the agent's protocol goes over starmole and SSH as it does now. An HTTP API belongs to the control
plane, if there is one, and not to each machine.

## What has to change

- The balancer and etcd's firewall zone list the control planes from the configuration. Both have to
  follow the cluster's own list, since control planes come and go without a new generation.
- The module's units start from an assignment as well as from options.
- `kube forget` also takes out what's written down, and works for a worker.

## Order

1. `request`, `admit` and `join` for a worker, in a cluster that's declared today.
2. Control planes, `create` and the copy of the keys.
3. `wrath cluster`, then the file.

`scenarios/native-cluster-join.toml`: four machines with one configuration become a cluster; a
request with another machine's name is refused; a machine that's taken out can't come back by
itself; a reinstalled one can be added again; and all of it upgrades as 0060 says.

## Rejected

- A machine that asks the cluster to join by itself, for someone to approve. It opens the cluster to
  requests from anyone who can reach it. A control plane for many machines may add it, as a list of
  machines that wait.
- starmole's certificate as the node's certificate. A cluster would stop when starmole's keys do,
  and could only be made of machines on one network.
- Removing what the file no longer has. A bad merge would empty a cluster.

## Open

- Whether 30 days is right. Shorter narrows what a removed machine can do, and strands more machines
  that were off.
- Replacing the cluster's keys while it runs (0059) is still missing.
- The copy of the keys needs post-quantum recipients before it protects anything for years.
