# 0052: Packages for users through the agent

Status: accepted, 2026-12-04. Builds on 0047 (the agent) and 0050 (one key per build).

## Context

`wrath shell`, `wrath run` and projects fetch or build packages into the store. On a machine the
store is `/wrath/store`, written only by root, so a user without sudo gets `Permission denied`
the first time they ask for a package the system doesn't have yet. Standalone homes went away for
the same reason (0017).

Something with root has to write the store. A group-writable store is out: paths are named by
their inputs, so any writer could put other content under a real name. A setuid helper puts
root behind every path it parses. That leaves something root runs on the user's behalf, and the
agent (0047) is most of it already: systemd starts one per connection, it speaks a versioned
protocol, and each front is trusted only for the identity it passes.

What a user gets this way should be what they'd get with sudo: a package from any grapes, any
revision of it, or a repository's own recipes, as `wrath shell github:owner/repo#app` or
`wrath shell github:wrath-os/grapes/1d06008#kubectl`. Settling for the running system's grapes alone would
leave out the part people use most once they have it.

That is safe in a shared store because of how it's addressed and built:

- A path's key is the digest of its recipe, its sources' hashes and its dependencies' keys. A
  recipe can only produce outputs under its own key, so whatever a user asks for can't replace
  what another recipe names.
- A source is fetched only over https or http, checked against the hash its lock pins, and kept
  by that hash. A `tree:` source reads only from its own repository.
- Every build root runs is sandboxed and runs as a uid that owns nothing, one per build
  directory, so a build can't reach the host or another build in progress.
- Recipes are TOML and modules are Starlark, which can't read, write or run anything beyond the
  files it loads from its own set. Evaluating a stranger's grapes runs none of their code.

What stays with the running system is who to trust for prebuilt paths: the caches and keys.
Letting a caller add one would let them put content under a key without building it.

## Decision

### One more front, for people on the machine

`wrath agent` gets a `local` front: `/run/wrath-agent-local.sock`, mode 0666, started by systemd per
connection like the starmole one, with `MaxConnections=` set. The caller is the uid the kernel
reports (`SO_PEERCRED`), never something it says, named `local:NAME`; its groups come from the
user database by that uid, as `local-group:NAME`. Each front has its own socket, so a local user
can never send a starmole identity line.

Root never needs the agent: the CLI writes the store itself when it can. So `local:root` gets
nothing a rule doesn't give it, like anyone else.

### `provide`: references in, store paths out

```json
{"verb": "provide", "packages": ["kubectl", "github:wrath-os/grapes/1d06008#helm"]}
```

```json
{"err": "fetched 2 paths (31 MB) from wrath"}
{"data": {"kubectl": "/wrath/store/…-kubectl-1.34.2",
          "github:wrath-os/grapes/1d06008#helm": "/wrath/store/…-helm-3.17.1"}}
{"exit": 0}
```

A reference is what `wrath shell` takes: a bare name from the running system's grapes, a source
the configuration declares, or a URL with the commit it's at, `github:owner/repo/REF#NAME`,
which is how another revision of grapes is named too.
The agent fetches a repository by commit over https, reads its lock and recipes, works out the
keys and makes the paths exist. Its lock must pin every source it uses: the agent writes no
locks, so an unpinned source is an error naming the recipe, as it is for any read-only lock.

Prebuilt paths come only from the caches the running system trusts, checked against the keys it
trusts. What no cache has is built where the configuration allows it:

```toml
[agent.provide]
# "yes" (the default): build what no trusted cache has, in the sandbox, as a uid that owns
# nothing. "fetched": only what a trusted cache has. "system": only what the running system's
# grapes has, and only from a cache.
build = "yes"
```

`provide` evaluates only the recipes it's asked for and what they depend on, never a module, so
after the fetch it costs what working out a handful of keys costs. Evaluation runs under a time
limit and the connection's cgroup, so a set that never finishes evaluating only stalls its own
caller.

The agent only makes paths exist. `wrath shell` links them and starts the user's shell itself,
as the user, as now. Each connection is its own process, so one `provide` per connection keeps
the process-wide state the builder has (where things are, which caches) per caller.

### Homes are the user's own modules

System modules make a generation root activates, so changing them is changing the machine,
which stays with whoever configures it. What a user configures for themselves (their packages,
their files, their user services) is a home, and homes come back on top of `provide`. A home's
configuration is evaluated like any other, its generation is a store path the agent builds
under the same rules, and the user activates it as themselves: links in `~`, units in their
systemd user instance. Nothing in a home needs root beyond writing the store. The details are
their own decision; this one makes them possible.

### What `clean` keeps

`clean` on a machine already keeps what its generations reach, following references. What people
keep joins them, so clean removes nothing someone is using:

- Paths in use: clean reads every process's executable, memory maps, open files, working and
  root directories and environment under `/proc` and keeps the store paths they name. A daemon
  started from a shell that has since exited keeps its paths.
- Sets in use: each set of packages someone asked for is recorded as
  `/wrath/work/roots/<uid>/<set>.json`, with its store paths. `wrath shell` and `wrath run` link
  a set's programs into `~/.cache/wrath/environments/<set>`, so a process whose environment names
  that directory, such as a shell whose `PATH` has it, keeps the set even while it runs nothing
  from it.
- Links a user keeps: a project's `.wrath/shell` and `wrath up`'s link are recorded with the set,
  and keep it for as long as they point at its directory, whatever its age. A link the user
  deletes or points elsewhere stops counting at the next clean.
- Recent requests: a set nothing holds goes once it was last asked for longer ago than clean's
  `--unused-for`, which clean on a machine honours for sets. A shell started again after that
  gets them back from the cache.

Recording a set and collecting take turns under one lock, and what came into the store in the
last hour stays anyway, so nothing goes between its fetch and its record. Age only decides when a
shell nobody runs and nobody linked is fetched again. The roots directory is 0700 per uid and
written only by root.

### The CLI asks the agent only when it has to

`provide` is the function `run` and `shell` use already. The CLI calls it directly when it can
write the store (root, or a checkout's own store) and asks the agent otherwise. The output looks
the same either way: the agent's `err` lines are the progress the CLI would print. With no agent
socket the error says how to turn it on. When the CLI and the agent disagree on the protocol,
the error names both versions and says the running system's `wrath` is the one that matches.

The agent builds with the running system's `wrath`. A project whose lock pins another `wrath`
gets its packages built by the running one, and keys that differ from what that `wrath` would
work out; `wrath shell` says so once.

### Who may

```toml
[agent.provide]
people = true    # the default
build = "yes"
```

By default everyone the configuration declares, but system accounts, may `provide`: the agent
module writes a `local:NAME` rule for each. A group would let in service accounts that share it.
`[agent] allow` adds rules, by `local:NAME` or `local-group:NAME` for people on the machine;
rules for calling machines never match them, nor theirs a machine.

Every call goes to the journal with the caller, the references and what was fetched or built.
The per-connection unit runs at a lower CPU and IO weight, so what people ask for waits for what
the machine itself does; one `provide` per caller runs at a time, under a lock per uid. Builds
share the store's lock per key, so two users asking for the same package build it once.

### Later: the same agent everywhere

The protocol name `wrath/agent/1` doubles as the ALPN identifier when a TLS listener tells
protocols apart by it. A remote caller is another front, identified by starmole's identity line
or a client certificate. `provide` means the same over every front, so a coordinator can ask a
node to fetch a role's packages ahead of a switch, and a machine managed only through its API
gets the verbs a person at it has.

## Compared with other store daemons and container engines

| Elsewhere | Here |
|---|---|
| A container engine's socket is root: a caller mounts any path and runs anything | `provide` takes references; nothing a caller sends becomes a path, a command or a mount |
| A "trusted users" setting lets some callers add caches and push unsigned paths | No such role: caches and keys come from the running system alone |
| Any caller can have the daemon build what it describes, evaluated on the caller's side | The same reach, evaluated by the agent from references, so a caller never sends a build plan |
| Evaluating a package set means evaluating much of it | Only the recipes asked for and their dependencies |
| Store daemons are socket-activated per connection and negotiate versions too | The same here |
| Collection keeps what processes and registered links reach | The same, plus recent requests kept for `--unused-for` |
| Build users made at install, a fixed number of slots | A uid per build from a range with no accounts, made by nothing |

## In the core, and outside it

Core, about 800 lines with tests:

- The local front: peer credentials, groups by uid, `local:` and `local-group:` in `allow`.
- `provide` over references, with read-only locks, the evaluation limit and
  `[agent.provide] build`.
- Roots: the `/proc` scan, registered links, recent requests, their lock with clean, and clean
  honouring `--unused-for` on machines.
- The CLI choosing between calling directly and asking the agent, through the client `--host`
  already uses, and the version message.

grapes: the agent module gets the local socket and its unit, enabled on every system, with the
default rule.

## Consequences

- A user gets any package from any grapes, revision or repository with no sudo, shared with
  other users and the system, and fetched from the caches the system trusts when they have it.
- Root evaluates recipes it never chose. Evaluation does no IO beyond its own files, builds are
  sandboxed as a uid that owns nothing, and keys keep outputs apart, so a hostile recipe can
  only waste its caller's time and its share of disk until clean.
- A sandbox escape becomes reachable by any local user allowed `provide`, where before it took a
  recipe the admin chose. `build = "fetched"` or `"system"` closes that on machines that want it.
- Clean never removes a path a process uses or a registered link points at.

## Rejected

- Only the running system's grapes: safe without it, as above, and it leaves out other versions
  and repositories' own recipes, which is most of the reason to have this.
- A per-user store for what a user chooses: every user would build their own copy, and nothing
  would be shared with the system.
- Callers sending a build plan instead of references: the agent would have to trust or recheck a
  plan it didn't work out.
- Roots by age alone: a daemon started from a shell, or a link in `~/bin`, would lose its paths.
- A long-running daemon with a queue: per-connection units and the store's locks are enough, and
  nothing needs to outlive its caller.

## Open

- Whether a caller that disconnects cancels a build in progress. Cancelling is the start.
- A per-user limit on what the store keeps for them.
- How a home's switch splits between the agent (store paths) and the user (links and units),
  as the homes decision.

## Order

1. The local front and `provide` over the running system's grapes, tested over a socket without
   systemd.
2. Roots: the `/proc` scan, registered links and recent requests, with clean.
3. `run`, `shell` and `up` asking the agent when they can't write the store.
4. References to other sources, revisions and repositories, with read-only locks.
5. The grapes module's socket. VM scenarios: a user without sudo runs `wrath shell jq` and
   `wrath shell github:owner/repo#app`; `allow` refuses a service account; clean keeps a path a
   running process uses and one a kept link points at, and drops an old request.
