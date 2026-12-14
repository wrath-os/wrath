# 0063: Reaching a cluster as yourself

Status: accepted as a direction, 2026-12-14. Signing in as a caller is built; every other part waits
until someone needs it. What's built meanwhile mustn't close off any of these ways.

## Context

`wrath --host cp1 kube kubeconfig` gives a certificate named after the caller, good for 12 hours.
Whoever may ask gets all of the cluster. The module has no option for a sign-in service, and
`endpoint` is one name or address that someone else has to keep working.

Clusters are reached in many ways: a load balancer and a sign-in service at a company, a shared
address at home, a private network for one that's never on the internet. starmole suits that last
one well, as it knows which machine and person is calling. It shouldn't be what a cluster needs.

## Decision

Getting to the API and saying who you are are two questions, and any answer to one goes with any
answer to the other. What a caller may then do is always Kubernetes' own roles.

| How to get there | For |
|---|---|
| A name or an address: a load balancer, DNS | Clouds, and networks that have one |
| A shared address the control planes hold in turn | A local network with nothing in front |
| starmole | A cluster that's on no public network, or behind NAT |

| Who you are | For |
|---|---|
| A sign-in service that speaks OIDC | People at a company |
| A short certificate for a starmole caller | People and machines on a starmole network |
| A certificate from `kube kubeconfig` | Whoever runs the cluster, also when the rest is down |
| A service account | Programs, as anywhere |

Nothing in a cluster depends on starmole: its nodes, its upgrades and the last two rows work
without.
Turning it on adds a way and takes none away. What each way needs is plain Kubernetes: kubectl, a
kubeconfig, role bindings. Someone who leaves wrath or starmole takes their roles with them.

### Every way ends at a working API server

Each node has a balancer on `127.0.0.1:7445` that passes connections to a control plane that
answers. It doesn't open them, so TLS goes from kubectl to the API server and the balancer needs no
rights. A way in that leads to any node's balancer is enough, whichever control planes are up.

It should ask whether an API server is ready, and not just whether it takes connections: one whose
etcd is down answers with errors. The API server can let anyone ask `/readyz` and nothing else.

### A sign-in service

```toml
[services.kubernetes.sign_in.company]
issuer = "https://id.example.com"
client_id = "kubernetes"
username = "email"
groups = "groups"
```

There can be several, as the API server's own configuration file allows. Names get the prefix
`company:`, so one service can't speak for another's people. kubectl gets the token with whichever
plugin people use.

### Addresses

`endpoint` is still the name kubeconfigs get. `names` adds others to the API's certificate, so one
cluster can be reached in several ways at once:

```toml
[services.kubernetes]
endpoint = "k8s.example.com"
names = ["10.0.0.100", "k8s.home.arpa"]
```

A shared address comes later, as an option of its own. The control planes have to be on one network
segment for it.

### As whoever the agent says is calling

`access` says which of the cluster's roles a caller has, named as in `[agent] allow`:

```toml
[services.kubernetes]
access = { "name:home" = "cluster-admin", "group:dev" = "view" }
```

| The agent says | In Kubernetes |
|---|---|
| `user:alice` | User and group `caller:user:alice` |
| No user | User `caller:name:laptop` |
| `name:`, `tag:`, `group:` | Groups `caller:name:home`, `caller:tag:ops`, and so on |

A node's id is longer than a certificate takes, so a caller is named by its name, tags and groups.

This isn't a starmole option. The agent knows its callers, on the machine as over starmole, and the
cluster goes by what it says. The prefix keeps a caller's group from ever being one of Kubernetes'
own, such as `system:masters`. Roles for a single namespace are made in the cluster with the same
groups. A line that's taken away takes the role away. The same line lets the caller ask the agent
for the certificate, so there's no second list to keep. Whoever hands out a tag hands out its role,
so `cluster-admin` for a `tag:` gets a warning.

kubectl can run a program to get credentials. `wrath cluster login NAME` has it run wrath, which
asks a control plane that answers for a certificate with the caller's names, good for 15 minutes.

Each node can also offer its balancer as a starmole service, `kubernetes-NAME`, for a cluster that's
on no network the caller reaches. That part isn't built.

A certificate can't be taken back. Someone revoked in starmole loses the connection and gets no new
one, and where the API is also open on a network, theirs works there for up to 15 minutes more.

### Closing the API to the network

The firewall opens the API to everyone today. `api_from` says which networks reach it, with nodes
always among them. An empty list leaves starmole, or a load balancer that has an address among the
nodes.

## Rejected

- A proxy that reads who's calling and acts as them. It ends access at once and serves programs that
  can't run anything. But it may act as anyone, so a mistake in it is the whole cluster, and on the
  caller's machine it's a local port that needs no credentials. It can be added for what needs it,
  with the same names.
- Only starmole, with the rest left to people to set up. Most who run Kubernetes have a load
  balancer and a sign-in service, and expect both to work.

## Order

1. `names`, `api_from`, `sign_in`, and the balancer asking for readiness. None of it needs starmole.
2. The way to the API over starmole.
3. A shared address.

## Open

- How kubectl moves to another node over starmole when the one it goes through is down. `starmole
  open` leads to one machine. It's proposed there that it picks among those that offer a service.
- `exec` sessions and watches go on after a certificate ends, until the connection is closed.
- People who share a machine. starmole names the machine and whoever signed in on it.
