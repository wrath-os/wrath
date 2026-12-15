# 0061: What a machine is, and what it's joined to

Status: accepted to try out, 2026-12-13. Using it decides what stays: expect parts of this to
change, or to be taken back, once the first step below has been lived with.

## Context

A wrath system is declared: written down, evaluated, planned and switched to. That's right for a
machine. It's a poor fit for how machines are connected, and for what they hold.

The Kubernetes module (0059) shows where it rubs. Every node's configuration names the cluster and
lists its control planes. Adding a fourth means editing the list, evaluating every node again and
switching all of them, to tell them something they could have been told in a second. The module
already works around this where it had to: etcd's members find each other and join by themselves.

Others sit at the two ends. A fully declared system wants everything known up front, and is slow
to change. An appliance driven by an API joins clusters in seconds, but its machines are whatever
was last sent to them. wrath should have the first one's machines and the second one's clusters.

## Decision

### Three kinds of thing

| | The system | Membership | Contents |
|---|---|---|---|
| Answers | What is this machine? | What is it part of? | What does it hold? |
| Examples | Kernel, disks, packages, versions | Its cluster, its part in it, the peers | Databases, volumes, pods |
| Said in | `wrath.toml`, in git | An assignment, through the agent | The service's own tools |
| Changes by | Evaluating, planning, switching | One call, in seconds | Using it |
| Goes back by | `wrath rollback` | Another assignment | A backup |

To place something, ask in this order:

1. Does changing it need something built or fetched, or a reboot? It's the system.
2. Is it about more than one machine, and could it change while they run? It's membership.
3. Would losing it lose someone's work? It's contents.

### Versions are the system

Which Kubernetes or Postgres a machine runs is in `wrath.toml`, as every version is. An assignment
never carries one. Upgrading a cluster is a change to the configuration that the machines take in
turn (0060). A machine whose version doesn't fit the cluster's is refused when it's assigned, with
the version it would need.

So a control plane can show that a cluster is behind and what to change, and can't change it. That
keeps the strongest property a fleet has: whoever takes over the control plane can't choose what
software runs.

### The configuration says what may be assigned

```toml
[services.kubernetes]
enable = true
version = "1.37"
node_networks = ["10.0.0.0/24"]
# No `cluster` and no `control_planes`: this machine can be given a place in one.

[agent]
allow = [{ from = "group:ops", verbs = ["status", "logs", "assign:kubernetes"] }]
```

The software is installed and waits. Twenty such machines have the same configuration and can be
built once, long before anyone knows what they're for.

Setting `cluster` and `control_planes` still works, and then the machine can't be assigned.
Every setting has one owner: an assignment fills in what the configuration left open, and one that
would say something else is refused, naming the line that says it.

### An assignment

```json
{
  "kind": "kubernetes",
  "cluster": "prod",
  "part": "control-plane",
  "peers": { "cp1": "10.0.0.1", "cp2": "10.0.0.2" },
  "labels": { "disk": "nvme" },
  "by": "alice",
  "at": "2026-12-13T16:00:00Z"
}
```

- The module declares what an assignment of its kind may say, with the types options have. The
  machine checks it against that. Nothing is evaluated and no generation is made.
- The machine keeps it outside generations. Rolling back changes what runs and never what the
  machine is part of.
- The module's services read it and do the joining, as they do today from the configuration.
- `peers` is only where to knock first. The cluster knows its own members after that.
- `wrath status` shows it beside the generation, with who assigned it and when.

Taking a machine out stops its part and keeps its data. Erasing the data is a separate call with
its own permission.

### Contents aren't declared

wrath doesn't describe databases, users in them, volumes or what runs in Kubernetes. A module may
offer to make something that's missing, such as a service's own database, and that's as far as it
goes: it never changes or removes what's there because a line did. What wrath owes contents is
snapshots, restoring them, and refusing a rollback that the data can't follow.

### Where a view of a cluster comes from

Each machine reports its own part, in fields every kind of cluster shares:

| Field | Says |
|---|---|
| `kind`, `cluster`, `part` | Which cluster, and as what |
| `version` | What it runs |
| `healthy`, `message` | Well or not, or null while that can't be said, and the reason in words |
| `votes` | Whether it counts towards a majority |
| `leader` | Who it thinks leads, if anyone does |
| `members` | The members it knows of |
| `sees` | The members it can reach |
| `details` | Labelled values of its own, such as how far a replica is behind |
| `actions` | What can be asked of it: drain, snapshot, promote |

From these alone a reader can say that two of three voters are left, or that two members disagree
about who leads, without knowing what etcd is. A new kind of cluster needs no change to whatever
shows it.

The agent runs beneath the cluster and needs nothing from it, so a cluster that's down still
reports, and can still be acted on: read logs, restart, restore a snapshot. A machine that's down
is known by its assignment and its last report, with how old that is.

### The control plane is optional

| You have | You get |
|---|---|
| wrath alone | A desktop or a server. Clusters can be written in the configuration |
| wrath and starmole | The above, and assigning and watching machines from the CLI |
| A control plane too | All machines in one view, their last reports, history, spare machines |

The control plane (fleet.md's coordinator) remembers assignments and reports. Machines hold their
own, so a lost one is rebuilt by asking them, except for machines that are gone as well. It never
runs on a cluster it manages. A person's action goes from their machine to the target, which
checks who they are; the control plane doesn't act for them.

The page and the CLI make the same calls. `wrath` is the CLI:

```sh
wrath machines                                          # every machine, and what it's part of
wrath cluster create prod --kind kubernetes --control-plane cp1,cp2,cp3
wrath cluster add prod w1 w2
wrath cluster status prod                               # works when prod doesn't
wrath cluster remove prod w2
wrath cluster export prod > prod.toml                   # to keep, or to make it again from
```

Each shows what it will do to which machines and asks, as `apply` does.

## Worked through

| | Kubernetes | Postgres | Replicated volumes |
|---|---|---|---|
| System | Version, kubelet settings | Major version, extensions | Kernel module |
| Parts | Control plane, worker | Primary, replica | Diskful, diskless |
| Membership | Cluster, peers, labels | Who follows whom | Which machines hold a volume |
| Votes | etcd's members | Whatever elects the primary | Diskful, and a tiebreaker |
| Contents | Everything in the API | Databases, roles | The data |
| Doesn't fit neatly | Pod network: fixed once made | Primary moves by itself | Many small clusters |

Two things come out of this. Some settings belong to the cluster and can never change, such as the
pod network: they're given at `create` and refused after. And a part can change without anyone
assigning it, as when a replica takes over, so a report says what a machine is and an assignment
only what it was asked to be.

## First step

An etcd module on its own, since it's half of Kubernetes and has no options to hide behind. Three
VMs with one identical configuration, then:

1. One command makes them a cluster.
2. A fourth joins and one leaves, with nothing evaluated and no generation made.
3. A member is rolled back, and is still a member.
4. Two of three are stopped, and `cluster status` still says what's there and what's wrong.

Go on if steps 1 and 2 take seconds and feel obvious. Kubernetes moves over next, then
the control plane's page. Postgres comes before the report's fields are called stable.

## What this changes

- fleet.md has a cluster as a file in git, `clusters/prod.toml`, and membership through roles. That
  becomes one way, for those who want it, and stops being the only one.
- vision.md says every change to a fleet is a reviewed change in git. That holds for what machines
  run, and no longer for what they're joined to.
- `cluster` is a new word and a new command. Nothing existing covers several machines that make up
  one thing.

## Rejected

- Keeping membership in git, with the control plane committing for whoever clicks. It gives the
  control plane write access to what decides all software, and joining still waits on evaluation.
- Membership only in the control plane's database. Losing it would lose the clusters.
- A cluster that picks its version, with software fetched apart from the system. It makes a second
  kind of generation with its own way back.

## Open

- A cluster's keys. Today they're secrets in the repository, made before the cluster is. With
  `create` they could be made on the first control plane and given to the others encrypted to their
  host keys, but then someone has to hold a copy for the day every control plane is gone.
- Reinstalling. A wiped machine has lost its assignment. Whether it gets it back by itself, or
  waits for someone to say so, decides how safe a stolen name is.
- Whether an assignment needs its own signature by the person who made it, or starmole's word for
  who is calling is enough.
- Two people assigning at once, with no control plane to put them in order.
- Exporting and applying a file comes close to declaring clusters again. What `create` does with a
  file for a cluster that exists is undecided.
