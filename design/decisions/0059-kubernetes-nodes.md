# 0059: Kubernetes nodes

Status: accepted, 2026-12-14; built. 0060 added guards and upgrading in order.

## Context

design/fleet.md (Kubernetes nodes, Modules as plugins) wants Kubernetes as a product on top of
wrath, with nothing in the core that knows it: modules and packages in grapes, commands through
the agent (0057), reconcilers for what can't be known when the configuration is evaluated. The
recipes existed and nothing used them. This is the first set of modules that forms a cluster, and
it's meant to find what the interfaces for such modules lack.

## Decision

### Every component is a package and a unit

containerd, etcd, the API server, controller manager, scheduler, kubelet, kube-proxy, flannel and
CoreDNS are packages the lock pins, run by systemd. Nothing that makes a node a node is pulled
from a registry:

- A node starts, and runs pods it has images for, with no network. The pause image is a package
  too.
- The plan shows a Kubernetes upgrade as it shows any other, a rollback takes it back, and
  `logs`, `units` and `bundle` cover the control plane.
- Integrity is the store's, as for everything else.

The other way, static pods for the control plane and DaemonSets for the rest, keeps a second
system with its own versions, images and logs beside the first.

### A cluster is a few options every node shares

```toml
# cluster.toml, included by each role in the cluster
[services.kubernetes]
enable = true
cluster = "prod"
node_networks = ["10.0.0.0/24"]
control_planes = { cp1 = "10.0.0.1", cp2 = "10.0.0.2", cp3 = "10.0.0.3" }
```

A machine is in the cluster because its configuration includes this, so picking the hosts of a
cluster is giving them a role, in `machines.toml` or at install. A machine named in
`control_planes` is one; a role, whose name is only known on the machine, says `control_plane =
true`. Workers aren't listed anywhere, so any number of them run the same system.

`node_networks` is where nodes' addresses are. It decides which of a machine's addresses the node
uses and who the firewall lets reach the kubelet, etcd and the pod network, so it has no default.

### What's known when evaluating, and what isn't

Units, configuration files and flags are rendered by the module. Four things depend on the
machine or the moment, and are scripts beside the module, run as its commands (0043) by its units:

| Command | When | Does |
|---|---|---|
| `kube prepare` | Before the node's units | Picks the node's address, writes certificates due |
| `kube join` | Before etcd starts | Joins the cluster's etcd as a learner, or waits |
| `kube bootstrap` | A person, once per cluster | Starts etcd as a new cluster here |
| `kube access` | Once the API answers | Applies the access rules nodes and admins have |

A unit runs a command as `wrath kube join`, so a script has one closed set of programs and one
input however it's started, and units need no mechanism of their own for either.

### Bootstrapping is asked for, and joining isn't

etcd with no data and no member that answers waits. `wrath --host cp1 kube bootstrap` makes a new
cluster there, and refuses when it has data or another control plane answers. Everyone else
joins: they ask the other control planes for the member list, drop an entry of their own name
(this machine has no data, so that member is gone), join as a learner and are promoted once
they've caught up. A reinstalled control plane comes back the same way with no command. A cluster
with one control plane has nobody to ask and bootstraps by itself.

### Secrets that make themselves

The cluster's keys are in the repository as secrets, since reinstalling the machines needs them:
one for control planes (three CAs, the service account key and the key that encrypts Secrets in
etcd) and one every node has (the CA's certificate and the token a new node joins with). A module
can say how its secrets are made:

```python
ctx.generate(
    ["kubernetes-control-plane", "kubernetes-node"],
    run = "kubernetes/keys.sh",
    uses = ["coreutils", "jq", "openssl"],
)
```

`wrath secret generate` runs, on the machine of whoever edits the configuration, what makes the
declared secrets that have no file yet, and encrypts the results as `secret edit` does. It
replaces nothing. `check` names it when such a secret is missing. This isn't Kubernetes': a
password nobody has to pick is one line in any module.

`[secrets.NAME] recipients` narrows who a secret is encrypted to, so workers can't read the
control planes' keys.

Leaf certificates are made on the machine from the CAs, live a year and are replaced a month
before they end. Kubelets get theirs from the cluster with the join token and renew them.

### Reaching a node's commands

`wrath --host cp1 kube status` runs a module's command on another machine through its agent, as a
`command:kube status` grant allows. `kube kubeconfig` prints a kubeconfig with a certificate that
lives for hours, named after whoever the agent says is calling, so nobody keeps an admin's
credentials and the audit log says who did what. The cluster gives `wrath:admins` cluster-admin;
nothing gets `system:masters`.

### Networks

- Nodes reach the API through haproxy on 127.0.0.1:7445, which passes connections to a control
  plane that answers, so a cluster needs no shared address or load balancer.
- `network = "flannel"` (the default) is flanneld as a unit, over VXLAN or WireGuard, with
  kube-proxy in nftables mode. `network = "none"` runs neither, for Cilium or another installed
  in the cluster.
- CoreDNS runs on every node on the cluster's DNS address, so a pod's lookups never leave its node
  and DNS doesn't wait on scheduling.
- Every rule is nftables'. The `iptables` program is there, since flannel looks for rules an
  older flannel may have left and doesn't start without it.

## What the system has for what such an OS ships as services

An API-only Kubernetes OS ships its own init, API daemon, trust daemon, discovery, syslog, time
and device services. Here they're things wrath has already:

| There | Here |
|---|---|
| The machine API and its roles | The agent's verbs, granted by `[agent] allow` |
| A trust daemon handing out node certificates | The host key and secrets; starmole's certificates |
| Cluster discovery through a service | `control_planes`, and etcd's own member list |
| A WireGuard mesh between nodes | flannel's `wireguard` backend, or starmole |
| An API load balancer on each node | haproxy from the module |
| System extensions | Packages and modules |
| Extra services in containers | Units in `[units]`, or a module |
| A dashboard | The agent's page on the starmole console |
| Snapshots of etcd, and its members | The module's commands |
| Typed resources to read and watch | `get:kubernetes`, which each node writes (0057) |

So an extension is a module: it renders units for what runs, adds commands for what a person
does, says how its secrets are made and writes status for what others watch. The agent serves
each of those without knowing the module.

## In the core

`wrath --host HOST COMMAND` for module commands, `ctx.generate` and `secret generate`,
`recipients` per secret, `libexec/cni` linked into the system, and several peers in a scenario.
The rest is grapes: the packages, one module and its scripts.

`scenarios/native-kubernetes.toml` is a cluster of one that runs pods.
`scenarios/native-cluster.toml` is three control planes and a worker: one command makes the
cluster, the others join, it goes on with a control plane stopped, one that's wiped joins again,
and one is forgotten.

Building them found two things wrong in every system, fixed on the way: the kernel had no cgroup
memory or CPU limits, so `MemoryMax=` and `CPUQuota=` did nothing, and systemd's epoch was 1970, so
it took the hardware clock for a broken one and set it back at every boot.

## Open

Before a cluster has nodes that aren't fully trusted:

- Kubelets' serving certificates are self-signed, so the API server doesn't check them; approving
  them needs something that knows which machine is which.
- The join token lets a node join under any name. Binding a kubelet's certificate to the
  machine's host key or starmole identity would close that.

Before a cluster holds anything that has to stay secret for years:

- The cluster's keys are encrypted to X25519 and SSH keys, which aren't post-quantum. Whoever copied
  the encrypted files can decrypt them if those keys are broken later, and encrypting them again
  doesn't help with copies. Secrets need post-quantum recipients, for this module and every other.
- Nothing replaces a cluster's keys while it runs: the CAs, the service account key, the key that
  encrypts Secrets in etcd and the join token. Changing who can decrypt them isn't enough once
  they may have leaked.

Later:

- A plain `reboot` asks no guard, so it neither drains the node nor checks etcd.
- Nodes ask any API server that accepts connections, also one whose own etcd is down, which
  answers with errors. haproxy can't ask `/readyz` without a certificate, and checking etcd's port
  would mean opening it to workers.
- The API through starmole, with its identities instead of certificates.
- The `kube` platform without a shell, PAM or sudo (0030).
