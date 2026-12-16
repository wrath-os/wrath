# 0057: The agent as a machine's API

Status: accepted, 2026-12-16. Steps 1 to 7 were built 2026-12-11, and `get` 2026-12-13; step 8
waits for signed releases.

## Context

The agent (0047) answers `wrath/agent/1` over starmole, a local socket for people on the machine
(0052) and SSH. It serves `facts`, `status`, `have`, `logs`, `send`, `apply`, `keep`, `rollback`,
`reboot`, `provide` and `store`, and a read-only page for the starmole console. `[agent] allow`
grants verbs by node, name, tag, user or group.

design/fleet.md wants it to become a machine's whole API: what an API-only OS offers (apply,
upgrade, reboot, logs, the kernel log, services, support bundles, typed state, lifecycle
operations), with authority from what the repository says and signed releases, systemd doing the
work, and nothing like a controller runtime on the machine. Looking at the agent with that in
mind:

1. `send` unpacks store paths under the names the archive gives, with no check that their content
   matches, and moves build records (`fixed/`, `refs/`, `listings/`, `actions/`, `e2e/objects/`,
   `builds/`) into `/wrath/work` with any name. The builder trusts a local `fixed/` record and
   uses the address it names. So a caller granted only `send` can plant a record and a path that
   a later build or upgrade runs as root. `send` and `apply` together are a root shell, which is
   fine for an admin but leaves nothing between "read" and "root".
2. A switch the agent starts is a child of the agent's unit. A switch that restarts starmole, the
   network or the agent kills itself partway (0047, Open).
3. The verbs are a fixed list in `agent.rs`. Module commands (0043) aren't built, so a module
   can't offer an operation through the agent.
4. `status --json` and `plan --json` say their `format`, but `facts` and the agent's answers
   don't, and no test holds the shapes, so nothing says when a reader written for one wrath
   can't read another's.
5. Reads are thin for diagnosing a machine: no plan, kernel log, unit list or support bundle.
6. A server can't turn the remote agent off while keeping the local socket.

No machine grants `send` today, so 1 is a hole in waiting.

## Decision

### Grants say how much power, verbs say what to do

The rules name grants. Most are one verb; the ones that change what runs are grouped by how much
they can do:

| Grant | Verbs | Can |
|---|---|---|
| `facts`, `status`, `plan`, `logs`, `dmesg`, `units`, `bundle` | the same | Read |
| `follow` | `follow` | Make the machine catch up with what it follows, as its upgrade timer would |
| `reboot` | `reboot` | Reboot or soft reboot into what's already chosen |
| `push` | `have`, `send`, `apply`, `keep`, `rollback` | Run any system: an admin |
| `command:NAME` | `command` | Run one module command; `command:*` for all |
| `provide`, `store` | the same | Local people only, as 0052 says |

`follow` can only delay or hurry what the machine would do anyway: it decides what it moves to,
from its own `[updates]`. Once signed releases exist, a signed rollback or wipe comes in under
`follow` too, checked against the keys the machine lists, since a key a person holds is what
authorizes it, not the caller. `keep` and `rollback` sit under `push` until then, because going
back can bring back a vulnerable system.

A rule that names `send` or `apply` is an error at evaluation, pointing at `push`. A rule that
gives `push` or `*` to a tag gets a warning in the plan: whoever issues tags could hand out root.
Name nodes, or a group signed in by a verifier you trust.

### What `send` takes

`send` belongs to `push`, so its caller may already run anything. It still checks what it can:
each path whose name is a hash of its content (0048) is hashed after unpacking and refused when it
doesn't match, so a broken or tampered transfer never lands under a name the store trusts. Build
records come only with `send`. A machine that follows releases never needs them: it fetches from
caches it trusts, and records come from their signed traces.

### Switches outlive the call

The agent starts every switch, `follow` and module operation as a transient unit,
`systemd-run --unit=wrath-op-ID --collect`, outside the agent's own unit and outside anything a
switch restarts. It writes an operation record before starting:

```json
{"format": 1, "id": "01JF...", "verb": "apply", "how": "now", "caller": "node:51f8...",
 "system": "...-system", "started": "2026-12-11T10:00:00Z", "state": "running"}
```

in `/wrath/operations/ID.json`, which the unit updates with its state and exit status as it
ends. The agent streams the unit's journal to the caller while the caller listens. A caller that
loses the connection asks `operation` with the id and gets the record and the output so far. A
request may carry its own `id`; the same id again answers with the existing record and starts
nothing, so a retry after a dropped connection is harmless. One switch runs at a time, as today.

This closes 0047's first open question, and the same records are fleet.md's operations.

### Versioned contracts

`status --json` and `plan --json` already carry `"format": 1`; `facts`, `hello` and the operation
record carry it too. Adding a field keeps the format; removing one or changing what it means
raises it. wrath reads the current format and the one before. A golden file holds the shapes, so
a change to one shows in review.

### Reads for diagnosing

- `plan`: `plan --json` against what the machine follows, as the console page shows it.
- `dmesg`: the kernel log for a boot, from the journal.
- `units`: the unit list, as `systemctl list-units --output=json` gives it, or one unit's status
  and its last lines.
- `bundle`: one JSON document of status, the plan, facts, generations, failed units, and the
  journal and kernel log of the last three boots, at most 2000 lines each, which goes over the
  agent's protocol as any answer does. It holds what `model.json` holds, which hides private text,
  and nothing from `/run/secrets` or a home.

File reads and a shell stay with starmole's own `shell` and its policy, which settles 0047's
second open question.

What a module's services say of themselves is `status.json` under `/run/wrath/status/KIND/`, with
`healthy`, a `message`, `every` and whatever else they add. `get` gives every kind the caller may
read, or one, each granted on its own as `get:KIND`. `wrath status`, `bundle` and the console page
show them by the same rule. A file three times older than its `every` counts as nothing heard, so
one that stopped doesn't pass for good news. Later, `watch KIND` (inotify).

### `follow`

`follow` runs what the machine's upgrade timer runs, now, as an operation. Until signed releases
exist, that means fetching its `updates.from` and applying as `[updates]` says, so a coordinator
or a person can make a machine catch up without being able to choose what it runs. With signed
releases, it looks for a newer one in its sources and applies it within the release's pacing
unless asked to skip the slot, which only a person's signed request may.

### Module commands

0043's `ctx.command` gets built: the system lists its commands in
`/run/system/etc/wrath/commands.json`, `wrath NAME` runs them on the machine, and the agent's
`command` verb runs them for a caller with `command:NAME`, arguments passed as a list and never
through a shell. A command the module marks `operation = True` runs as an operation, with an id
and a record. A module can't give a command a built-in verb's name.

### `[agent] expose`

`expose = "remote"` (the default where starmole runs), `"local"` (only the socket on the machine,
for `provide` and `store`) or `"off"`, which loses `provide` (0052) too.

## In the core, and outside it

Core, about 1500 lines: grants and the `send` check (200), operations and transient switches
(400), formats and golden tests (150), `plan`, `dmesg`, `units` and `bundle` (250), `follow`
(80), module commands in evaluation, the CLI and the agent (400), `expose` (40). What it lets go
of: the agent running switches itself, and the per-verb rules for `send` and `apply`.

grapes: the `agent` module's rules and `expose`, and modules marking their commands as
operations.

## Order

Each step has a test that fails before it and a scenario where it needs a machine.

1. Grants with `push`, and the `send` check. Done when a caller with only `follow` or reads is
   refused `send`, and a tampered path named by its content is refused (unit tests in
   `agent.rs`, the `native-starmole` scenario).
2. Operations: transient switches, records, ids. Done when an apply that restarts starmole and
   the agent's socket finishes, and the caller reads its record after reconnecting
   (`native-starmole`); the same id twice runs once.
3. Versioned `status --json`, `plan --json`, `facts`, with golden files.
4. `plan`, `dmesg`, `units`, `bundle`. Done when a VM with a failing unit is diagnosed to it with
   agent verbs only.
5. `follow`.
6. Module commands, on the machine and through the agent; the first one is restic's
   `backup now`.
7. `expose`.
8. Then, with design/fleet.md's later steps: `get` and `watch`, signed requests for rollback and
   wipe, and an unprivileged front that parses requests with a root helper doing a fixed set of
   actions.

## Rejected

- A gRPC API with roles in client certificates: authority comes from the repository and from
  signatures, and JSON lines over starmole already work with every client wrath has.
- A store of typed resources with controllers on the machine. systemd runs things; reconcilers
  are ordinary services a module ships, writing status files.
- Applying a configuration sent through the agent. Intent lives in git; the agent moves a machine
  between systems someone built or signed.
- Writing files through the agent.

## Open

- Whether soft reboot is a grant of its own.
- How long operation records are kept, and whether `clean` prunes them.
- The signed request's format, shared with releases once those exist.

## Built so far

- Step 1: `push` gives `have`, `send`, `apply`, `keep` and `rollback`, and a refusal names it.
  grapes' `agent` module refuses a rule that names one of those verbs, or anything that isn't a
  grant, pointing at `agent.allow`. `send` hashes each path a sent build record names and takes
  nothing when one doesn't hold what its name says. Modules warn with `ctx.warn`, which points
  at the option as `ctx.error` does and lets evaluation go on, and the `agent` module warns when
  a rule gives `push` or `*` to a tag. `wrath dev test --source` reaches the builds a scenario
  runs, so a scenario can test a wrath checkout against another store.
- Step 2: `apply`, `keep` and `rollback` run as `wrath-op-ID` transient units with
  `ExecStopPost=wrath agent --ended ID`, which ends the record in `/wrath/operations` from
  `$SERVICE_RESULT` and `$EXIT_STATUS`. Both name the wrath by its store path, since the switch
  moves `/run/system`. The agent follows the unit's journal to the caller, saying
  `{"alive": true}` every few seconds, and sends the record last. `operation` (under `push`)
  follows one again, skipping the lines the caller already has. `--host` sends an id with each
  switch; when the stream goes quiet or breaks, it reaches the agent again and asks for the
  operation. A starmole stream whose far end restarted doesn't always close, so silence counts
  as a break. `native-starmole` restarts starmole and the agent's socket in its switch.
- Step 3: `facts`, `hello` and the operation record carry `format`, as `status --json` and
  `plan --json` did, and `--host` refuses facts in a format newer than its own, or more than one
  older. `crates/cli/tests/json-shapes.txt` holds the shape of `plan --json` and the fields of
  `status --json`, blessed with `WRATH_BLESS=1`.
- Step 4: `plan`, `dmesg`, `units` and `bundle`, each a grant of its own. `plan` keeps its
  answer as the console page does, which now shares it. `units` without a unit is
  `systemctl list-units --output=json`; with one, its status, ending with 0 when it failed, since
  that's the answer. `native-starmole` gives the server a unit that fails, and the laptop finds
  it with `units`, the unit's status, `dmesg` and `bundle` over `starmole open --stdio`.
- Step 5: `follow` runs `wrath apply --automatic`, what `wrath-upgrade.service` runs, as an
  operation, so the machine moves to what its own `[updates]` say and the caller chooses nothing.
  Whoever may `follow` may also follow an `operation` again. `native-follow` runs it through
  `wrath agent`.
- Step 6: `ctx.command(name, run, uses, input, root, operation, doc)`. The script beside the
  module goes into the model, and the build puts it under `etc/wrath/commands/` with its input as
  JSON and `commands.json`, which lists each command with a `PATH` of only its `uses`. `wrath`
  itself is the launcher: a subcommand it doesn't have is looked up there, and `--help` lists
  them. A module passes `input`, values it read with `ctx.read`, instead of 0043's `reads`, so
  what a module reads stays what its code reads. Evaluation refuses a name that starts with a
  built-in command or that another module adds, and packages there's no recipe for, pointing at
  the `ctx.command` call. The agent's `command` verb is allowed per name, `command:NAME`, and a
  command marked `operation` runs as one. The first command is restic's `backup now`, checked in
  `native-hardened`, on the machine and through the agent. `unlock enroll` stays in Rust: since
  0043 it pins volume keys in signed images, checks the Secure Boot policy and re-signs boot
  entries, all of which is wrath's own code, so a script would only call back into it. 0043's
  stubs and its shell check aren't built yet.
- Step 7: `agent.expose`, all in grapes' agent module. `remote` (the default) is as before;
  `local` keeps only the socket on the machine, and starmole serves no `wrath`; `off` makes no
  socket. Rules for callers on other machines are a warning unless something remote reaches the
  agent, as is any rule with `off`, and a tag given `push` or `*` is only warned about when it's
  remote. The `agent-local` module test holds what `local` renders.
- `get`: the agent gives the status files under `/run/wrath/status/`, every kind the caller may
  read or one, each granted as `get:KIND`, and `wrath status` shows them by the same rule.
