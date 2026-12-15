# 0064: One path for Kubernetes nodes

Status: accepted, 2026-12-15. Built the same day, in the four steps below.

## Context

A node gets into a cluster two ways: its configuration names the cluster (0059), or it's given one
while it runs (0062). They share units and little else. A declared node reads secrets and a join
token, an assigned one reads what admission gave it, and `prepare`, `report`, `leave` and others
branch on which it is.

The module does its work in 24 shell scripts, about 1,750 lines, wired up by 1,200 lines of
Starlark. The bugs found while finishing 0062 came from how they're made rather than what they do:

- A node's state is spread over five files (`assignment.json`, `control-planes.json`,
  `cluster.json`, `node.env`, `haproxy.cfg`), each remade by a different script at a different
  time. A worker got a list half a minute old, and two runs of `prepare` left an empty file.
- JSON goes through jq strings, so a mistake shows when it runs. The approval of renewed node
  certificates never worked, and every node would have dropped out after 30 days.
- They can only be tested in VMs, and nothing checks a script against the tools its command has.

A coordinator, channels and rollouts come next (fleet.md). They need a node to say how it is in a
fixed shape, and verbs they can call the way `wrath cluster` does.

## Decision

### One record, wherever it came from

Each node keeps what it's part of in one file, `/var/lib/kubernetes/membership.json`:

```json
{
  "cluster": "prod",
  "part": "worker",
  "name": "w1",
  "address": "10.0.0.21",
  "control_planes": { "cp1": "10.0.0.1", "cp2": "10.0.0.2" },
  "ca": "-----BEGIN CERTIFICATE-----...",
  "from": "admission",
  "by": "alice",
  "at": "2026-12-15T09:00:00Z"
}
```

A declared node writes it at boot from its configuration, with `"from": "configuration"`, and
refuses to be assigned, as 0061 says. An assigned node gets it from admission. Everything after
that reads only the record: certificates, the balancer, kubeconfigs, leaving, reports. Declared
clusters become a layer over assigned ones, and differ only in how a node first gets in:

| | A control plane gets the cluster's keys | A worker gets in with |
|---|---|---|
| Assigned | From admission, encrypted to it | A certificate admission signed |
| Declared | As a secret | A join token, as a secret |

From there on, renewal, leaving and reports are the same.

`control_planes` in the record is where to knock. The node keeps it current from the cluster, and
no other file has a copy.

### A program instead of scripts

`wrath-kube` is a Rust program in wrath's workspace, `crates/kube`, built by its own recipe from
wrath's tree. Like the agent it's a package and isn't counted in the core. Each module command
becomes one line that runs it, with the names and arguments the commands have now.

- One lock. Every verb and the timer take `/run/kubernetes/lock`, so nothing writes beside
  anything else.
- The record has one writer, and every file is written whole, through the core's write path.
- At first it talks to the cluster through kubectl and etcdctl, reading their JSON into types, so
  it does what the scripts did and can replace them one at a time. Certificates are made with a
  Rust library instead of openssl's command line.
- Its logic has unit tests against recorded JSON. The VM scenarios stay as they are and prove each
  step.

### One converge step

`prepare` and the part of `report` that follows the control planes become one step. From the
record and what the cluster says, it makes the certificates, kubeconfigs, balancer and etcd
settings, writes what changed, and restarts only the units that use it. It runs at boot, on the
timer and at the end of every verb, so a node that missed something catches up the next time.

### Reports in the shape 0061 gives

The timer writes the fields every kind of cluster shares: `kind`, `cluster`, `part`, `version`,
`healthy`, `message`, `votes`, `leader`, `members`, `sees`, `details` and `actions`. `wrath kube status --json`
prints them, and the agent, the console and a coordinator read the same thing.

### What a coordinator uses

- The verbs `wrath cluster` calls through the agent: `request`, `admit`, `join`, `leave`,
  `forget`, `membership`. A coordinator calls them the same way, with its own identity, and a
  machine decides whether to let it.
- Upgrades stay as 0060 has them: each node takes the new system from its release and takes its
  turn in the cluster under guards. A rollout across a cluster needs nothing new from the module.
- `kube hold` and `kube release` keep nodes from taking a turn, and let them again. They only
  delay, so they can be handed out widely.
- Channels need nothing from Kubernetes: the version is the system's, and the release says it.

## Order

1. The crate, the lock, the record and converge, replacing `prepare` and the list in `report`.
   Declared nodes write their record at boot.
2. Admission and leaving: `request`, `admit`, `join`, `leave`, `forget`, `approve`, `credential`.
3. Upgrades: the guards, `upgrade`, `health`, `compare`, snapshots. Then `hold` and `release`.
4. Reports in 0061's fields.

Each step deletes the scripts it replaces, and the scenarios run after each. No clusters are in
use, so nothing converts old files.

## What it lets go of

The shell scripts and their jq, four of the five state files, and the branches between declared
and assigned nodes. The Starlark gets shorter where it describes each script's tools.

## Rejected

- Go. The official libraries suit programs that live in a cluster and watch it. This one runs short
  operations on a node, and in Rust it shares wrath's write path and identity, with one language
  for one maintainer.
- A ready-made installer for Kubernetes. It brings join tokens, pods that run the control plane and
  steps of its own, which don't fit plans and tiers. Anyone may still use one on wrath.
- Keeping the scripts, with a lint and one state file. It fixes the races and leaves most testing
  in VMs.
- Dropping declared clusters. A fleet that keeps its clusters in git wants them.

## Open

- Declared workers keep a join token. They could be let in by host key, listed in the
  configuration, once enrolment (fleet.md) gives machines known keys.
- A Kubernetes client library instead of kubectl, if a verb needs watches or the subprocesses get
  in the way.
