# 0047: Reaching a machine over starmole

Status: accepted, 2026-11-30.

## Context

`--host NAME` reaches another machine over SSH: wrath runs shell steps there through `ssh` and
`sudo`, and sends what the machine's store lacks as a tar stream (`crates/cli/src/host.rs`). It
needs SSH open, a login that can become root, and gives whoever runs it a root shell's worth of
power. A fleet (design/fleet.md) wants machines reached behind NAT with nothing open, calls
authorized per verb, and the same path for the coordinator as for a person.

starmole (`github.com/starmole-dev/starmole`) is now there to build on. What it offers:

- A node is an ed25519 key; its public key is the node id, and a certificate signed by the
  network key gives it a `name`, `tags`, `user` and `groups`. Peers are dialled by name or id,
  never by address. The daemon reads its key from the systemd credential `starmole.identity`.
- A machine offers a local socket to the network with `[services.NAME] connect = "/path.sock"`.
  Callers need the capability `service:NAME` from that machine's `[[allow]]` rules (or rules
  signed into the network's policy). With `identity = true` the socket first gets one JSON line
  saying who called: node, name, tags, user, groups.
- `starmole open host/NAME --port N` gives the caller a local TCP port to such a service. The
  daemon's own socket can also hand a client a stream to any peer and protocol, but only through
  its internal framing.
- Invites (`starmole invite`, `starmole join`), certificate renewal, revocation, an audit log,
  and sign-in through verifiers such as SSH certificates.

Not there yet: a stream on stdin and stdout and a list of what a peer offers (both coming),
DNS names, binding a node key to an SSH host key, and packages.

## Decision

### The agent is a starmole service, served by wrath itself

`wrath agent` is a mode of the wrath binary, run by systemd for each connection
(`wrath-agent.socket` with `Accept=yes`, a unix socket the starmole daemon connects to). Nothing
runs between calls, it links no starmole code, and each call runs the same function the CLI
does. The machine's starmole daemon does the rest: its identity, certificate, renewal, the
network policy and the audit log.

The agent speaks its protocol on whatever stream it's handed, so starmole is one front of
several. Each front is trusted for the identity it passes: starmole's identity line, root for
`ssh NAME sudo wrath agent`, a client certificate for a TLS listener if one is ever wanted. The
socket is reachable only by the front's user, so nothing else can claim an identity on it.

starmole's side, from a module:

```toml
# /etc/starmole/config.toml, rendered by grapes' starmole module
[services.wrath]
connect = "/run/wrath-agent.sock"
identity = true

[[allow]]
from = ["tag:admin", "group:ops"]
caps = ["service:wrath"]
```

### What the agent does, and who may

The protocol, `wrath/agent/1`: after starmole's identity line, the caller sends one JSON request
and reads JSON lines back, output as it comes and an exit status last.

| Verb | Does |
|---|---|
| `hello` | The protocol and the verbs this caller may use |
| `facts` | What the caller plans against: the model that runs, what it was built from, the role on record, an unfinished switch |
| `status` | `status --json` |
| `have`, `send` | The store paths the machine lacks, and a tar stream of them |
| `apply` | Switches to a system already in its store: now, `--boot`, `try --for`, `try --boot` |
| `keep`, `rollback` | As on the machine |
| `logs` | The journal for a unit or a boot, streamed |
| `reboot` | Reboots, or soft reboots |

starmole decides who reaches the agent at all; the configuration decides what each caller may
do, by the identity starmole passed. That identity is the calling machine's certificate: its
name, tags, and the user and groups of whoever signed it in, as a person's laptop is. A local
account never acts as itself over starmole, only as its machine.

```toml
[agent]
allow = [
  { from = "group:ops", verbs = ["status", "plan", "logs"] },
  { from = "tag:admin", verbs = ["*"] },
]
```

A call that isn't allowed is refused with what would allow it. Every call is logged to the
journal with who made it.

### `--host` picks the way

`--host NAME` goes through the agent when the local starmole daemon knows `NAME`, and over SSH
otherwise; the plan's first line says which. The remote steps `host.rs` runs become agent calls,
and the two ways differ only in how the stream opens, `ssh NAME sudo wrath agent` or starmole,
so `status`, `plan`, `apply`, `try`, `keep`, `rollback` and `--watch` work the same over both. Selectors (`role:NAME`, a tag)
come with the coordinator.

The caller's side runs `starmole open --stdio NAME/wrath`, a stream on stdin and stdout as
`ssh -W` gives, and `starmole services NAME --json` to learn whether `NAME` offers the agent.
starmole is adding both. Opening streams uses the machine's identity, so only root, the
daemon's own user and its `[daemon] operators` may; the person running `wrath --host` is one of
those on their own machine, which the starmole module can set from the configuration's users.

### Identity

As design/fleet.md says: the SSH host key is the machine's identity, and starmole gets a node key
of its own, made at first boot, sealed with `LoadCredentialEncrypted=starmole.identity` where
there's a TPM. Joining uses an invite, kept as a secret, until starmole can check a node key
signed by the host key at enrolment; then the host key is enough.

### In the core, and outside it

Core: `wrath agent` with its verbs and `[agent] allow`, and the agent transport for `--host`.
They reuse what `host.rs`, status and switching already do; a few hundred lines.

grapes: a `starmole` package, in the public cache once its repository is public, and module
(config, the identity credential, joining with an invite, `[services.wrath]` and its
`[[allow]]`), and an `agent` module for the socket and unit.

### A page for the starmole console

`wrath agent --front block` serves the machine's page for the starmole console, as the service
`wrath-ui` (grapes' `agent` module offers it beside `wrath`). starmole's identity line comes
first, then HTTP: the block manifest at `/.well-known/starmole/block` and the page at `/`. The
page is what `status` and `history` say, for a viewer `[agent] allow` gives `status`: where
the running generation came from, the last automatic upgrade and whether what runs was applied
by hand since, and the recent generations with what changed. For a viewer also given `plan`,
it says what catching up with the configuration would change, from `plan`, loaded after the
page and kept for ten minutes while the machine runs what it was planned against. `status`
alone doesn't cover that, since working out a plan has the machine fetch and evaluate its
configuration. The page asks again for what
runs every 15 seconds (`/now`) and for the plan every minute. It lists the verbs the viewer may
use. Its buttons catch up, switch to
another generation and reboot, each shown to a viewer who may. A press sends the agent's own
request as a `POST` to `/do`, which takes those three verbs, answers with the agent's own lines and
goes through the same rules, so the viewer's own machine is what's authorized, never a user the
page is told about. The page picks the operation's `id`, so when a switch restarts starmole it
asks again and follows the one that runs. `/do` wants a header that another site's page can't
send, beside what the console's gateway already refuses.

A fleet view comes from the coordinator's own block, and from the console showing every
machine's page together; each machine still decides what its viewer sees.

## Consequences

- A machine is reachable for wrath with no port open and no SSH login, and a person can be given
  `status` and `plan` without root.
- The agent depends on the starmole daemon running, so a change to starmole, networking or the
  agent is applied as a `try`, kept once the caller reaches the agent again.
- SSH stays: for machines without starmole, and for getting one going.

## Rejected

- The agent as a starmole node of its own, embedding the library: a second key and certificate
  per machine, iroh in an agent binary, and the policy and audit the daemon already has done
  twice. Worth it only if servers should run without the daemon.
- `starmole exec NAME -- wrath ...`: works today, but needs the `exec` capability, a shell's
  worth of power, where the agent is per verb.

## Open

- A switch can restart the agent's own unit, or starmole, while it runs. The agent keeps the
  switch going when the caller is gone, but a switch started from a unit the switch stops dies
  with it, so the agent unit or the switch it starts runs outside what a switch restarts.
- Whether the agent hands out file reads and a shell under policy, or leaves those to starmole's
  own `shell`.
- How the coordinator, also a starmole node, is told apart from people in `[agent] allow`: a tag
  of its own is the likely answer.

## Order

1. `wrath agent` and its verbs over a local socket, tested without starmole.
2. The transport split in `host.rs`, with the agent reached through a local starmole.
3. The grapes `starmole` package and module, and the `agent` module; a VM scenario with two
   machines on a starmole network where one applies to the other through the agent.
4. Joining by host key, once starmole can check it.
