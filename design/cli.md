# The command line (draft)

A draft of the command set, so new commands fit one scheme. Nothing here is final; "What's
built" near the end says how far along it is.

## Principles

- One tool, one verb per job. The same verb works for the system, a user and a project; which
  one it acts on comes from where you are, and the first line of output says which.
- Plain words: package, source, lock, plan, generation. Backend words like derivation, flake,
  attribute path and closure only show up in `--verbose` output and `why`.
- Anything that changes a machine shows the plan first and says when the change takes effect:
  now, at the next login, after a soft reboot, or after a reboot.
- Trying something never changes anything. Keeping it writes it into your TOML, so nothing a
  command does lives outside the configuration.
- Every command has `--json`, and the CLI is a thin layer over the same calls a GUI or a remote
  API would make.

## Where a command acts

A command acts on one configuration, its context, found in this order:

1. `-C DIR`, a configuration directory, or `-C URL`: `github:owner/repo[/ref]` or an `https://`
   archive, with `//dir` for a configuration in a subdirectory, such as
   `github:johnae/machines//framework`. A configuration from a URL is read as it is, at its newest
   commit, and its lock is never written (0040).
2. The nearest directory upwards with a `wrath.toml`, a project.
3. For anyone but root, their home of their own, `~/.config/wrath/home.toml` (0053).
4. Where the running system upgrades from, its `updates.from`, when it names one.
5. The system's configuration in `/etc/wrath`, when it has `system.toml` or `roles/` (0051).

`--home` and `--system` pick the home or the system from anywhere, even in a project; root has
no home, so `--home` is refused for it.

```console
$ wrath plan
system /etc/wrath (neptune)
packages
  ~ ripgrep (tier: live)
      14.1.0 -> 15.2.0
1 change, tier: live
```

Another machine is managed from where you have a checkout: `plan --host NAME`, `apply --host NAME`
and `try --host NAME` build here, copy what the machine lacks over SSH, and switch it with the new
system's own wrath. `NAME` is what `ssh NAME` reaches, so `~/.ssh/config` applies, and
`WRATH_SSH` replaces the `ssh` command, such as `WRATH_SSH="ssh -p 2222"`. The login needs
root, or sudo, which asks for its password once.

```console
$ wrath apply --host root@framework
```

## Naming a package

Everywhere a package is named, on the command line and in TOML, it's written the same way:

```text
[source#]name[@version]
```

| You write | You get |
|---|---|
| `jq` | jq from the recipes of the grapes your lock pins |
| `node@22` | node's 22 line, one grapes keeps beside the default |
| `jq@1.7` | jq 1.7 from the newest version of grapes that had it (planned) |
| `acme#jq` | jq from the recipes in the source you named `acme`, on the command line (in `packages`, planned) |
| `github:owner/repo/REF#jq` | jq from the set at that commit, such as an older grapes, on the command line |

### Which jq is `jq`?

The one your configuration would give you. Recipes live in grapes, a source of its own, so the
version of grapes your lock pins decides every package's version and source. `wrath run jq`
builds that recipe, or finds it in the store already, and nothing else changes. It never quietly
means "whatever is newest today".

Every command that picks a package says where it came from, on stderr:

```console
$ wrath run age -- --version
age from grapes 1d06008, 2026-10-30
v1.2.1
```

The first line names the version of grapes the package's recipe comes from, or says it's from a
checkout of grapes.

### Versions

A package can have lines grapes keeps beside its default, such as `node@22` and `kubectl@1.35`.
They're built, cached and updated like any package; a bare name is the default (0065).

`jq@1.7`, a version grapes no longer keeps (planned), means the recipe from the newest version of
grapes that had jq 1.7, built from that version. The store is content-addressed, so whatever comes
out the same as what you have is shared, and an older version costs only what differs.

### Trying, then keeping

```console
$ wrath run jq -- --version      # runs it, changes nothing
$ wrath shell jq ripgrep         # a shell with both, changes nothing
$ wrath add jq                   # writes it into your TOML
```

`add` writes what you typed, `packages = ["jq"]`.

## Commands

The machine:

| Command | Does |
|---|---|
| `wrath status` | What's running, whether it matches the configuration, and anything waiting for a login or reboot |
| `wrath plan` | What would change |
| `wrath apply` | Shows the plan, asks, switches, and says when the change takes full effect. `-y` skips asking. Also takes a system built before: `wrath apply PATH`. `--boot` makes it the system booted next without switching now, and `--automatic` is what the upgrade timer runs (0040) |
| `wrath try` | Like `apply`, but rolls back after five minutes unless you run `wrath keep` |
| `wrath history [N [M]]` | The generations, each with what changed in it; with N, what changed in generation N, and with two, between them |
| `wrath rollback [N]` | Back one generation, or to generation N |
| `wrath build [PKG...]` | Builds the configuration's system without switching, or the packages named, and prints where each is. `--role` builds another of its roles, `--image` a disk image, and `-o PATH` links the result there, and `--check` runs packages' smoke commands and their own tests |
| `wrath clean` | Removes old generations and what only they used, after showing how much it frees, on a builder what no build used within `--unused-for` (14 days), on a machine the packages people asked for, used or linked to by nothing, longer ago than that, what builds made that nothing left uses (`--raw`: all of it), and disk images of systems it removed |

Packages:

| Command | Does |
|---|---|
| `wrath run PKG [-- ARGS]` | Runs a package without installing it |
| `wrath shell [PKG...]` | A shell with those packages; with none in a project, the project's environment |
| `wrath up` | Runs a project's services, in dependency order, until you stop them |
| `wrath add PKG...` | Adds packages to the configuration and locks them; `--user USER` for a user's packages |
| `wrath remove PKG...` | Removes them |
| `wrath search [TEXT...]` | Finds packages by name and description, in the grapes the configuration pins |
| `wrath info PKG` | Versions, where each comes from, what's installed and what a change would download (not built yet) |

The lock:

| Command | Does |
|---|---|
| `wrath update [SOURCE...]` | Moves sources to their newest versions; single packages are planned |
| `wrath update --list` | Each source with what it follows, where it's pinned and how old that is |
| `sudo wrath setup` | Sets up a Linux machine without a wrath system for homes: the store, `/wrath/bin/wrath`, the agent and `PATH`; `--remove` undoes it but the store |

There's no `lock` verb: `check`, `apply` and `add` pin whatever is new. `--locked`, on any
command, writes no lock: the configuration's or a recipe's, and fails where one would change.

Recipes, styles and modules come from grapes (github.com/wrath-os/grapes), a source the lock
pins on its own as `grapes`. A configuration needn't declare it: the lock pins
`github:wrath-os/grapes` the first time a command reads the configuration, `[sources.grapes]`
points it elsewhere, `wrath update grapes` moves it, and `--source grapes=DIR` (or
`WRATH_GRAPES`) builds from a checkout for one command. Every system carries the grapes it was
built from at `/run/system/grapes`, which commands use offline when the lock pins that same
version, and never in place of another.

The lock pins wrath too, as the source `wrath`: its evaluator and builder. `wrath update` pins
the wrath you're running, and `[sources.wrath]` says where wrath is fetched from
(`github:wrath-os/wrath`). A version of wrath other than the one the lock pins says so.

A newer grapes can rebuild packages the configuration never mentions, such as a kernel with
other options. Each system records which packages it was built from, and `plan` compares that
with today's recipes, so a rebuilt package shows with the tier it takes:

```console
$ wrath plan --host framework
packages
  ~ linux (tier: reboot)
      rebuilt
  + bubblewrap (tier: live)
2 changes, tier: reboot
```

Understanding the configuration:

| Command | Does |
|---|---|
| `wrath check` | Evaluates the configuration and reports errors, without building, and pins anything new in it. With `--locked` it fails instead of pinning, for CI |
| `wrath why THING` | Where an option's value, a file such as `/etc/nginx/main.conf`, or a package comes from |
| `wrath options [PREFIX]` | The options there are, with their types, defaults and docs |

Secrets: `wrath secret edit NAME` and `wrath secret rekey`; in a home, `wrath secret recipients`
prints its key on this machine.

Binary caches (0038): `wrath cache key NAME FILE` makes a signing key and prints its public half;
`wrath cache push DIR --key FILE` pushes everything built here that the cache lacks. `wrath cache
clean DIR` removes what `push --current` wouldn't push and wasn't pushed within `--newer-than`,
keeping what that refers to. Any command
that builds takes `--cache URL` (a directory or http(s)) and `--cache-key KEY`, repeatable, and
fetches a package signed by a trusted key instead of building it. The flags stand in until the
configuration says where caches go.

Setting up a machine: `wrath install -C DIR [--disk NAME=/dev/...] [--role NAME] [--name NAME]`,
from wrath's image or a checkout with its builder, lays out the disks the configuration describes with
systemd-repart, encrypts them with a passphrase it asks for, builds the system onto them and
records the machine's role and name. It refuses disks that have partitions unless given `--wipe`.
The machine's SSH host key and initrd key, kept encrypted in `secrets/machines/NAME/` (`wrath secret
machine NAME` makes the host key), are decrypted into it with `--identity FILE`, which stays where
install runs, or with the passphrase they were also encrypted to. Without `--disk`, it finds
the disks the configuration describes by kind and size, refusing to guess when more than enough
fit, and records them on the machine.
With `[unlock]`, install enrolls the TPM, and the initrd can be unlocked over SSH.

`wrath install --host NAME` installs another machine booted from a live system with the agent:
the system is built where the command runs and sent with the machine's keys, decrypted there, and
the live system lays out its disks (0070). `wrath machines` on its own asks every machine how it is,
with a line for each and one for each cluster (0074). A fleet's machines start pending: an installer joins
starmole with an enrolment invite as `pending-ID`. `wrath machines pending` lists them with
their hardware, `wrath machines accept pending-ID --as NAME --role ROLE` writes the machine's
entry in `machines.toml` with its firmware UUID and the digest of its TPM's endorsement key, once
it proves it has that TPM, by which `machines pending` and `install --host` then know it, and
`wrath machines remove NAME` revokes its starmole key and takes the entry out. `wrath machines
reset NAME` has a machine with a base partition erase its data disks through base, with a
request signed by a key it lists in `agent.reset_signed_by`, and come back pending for `install
--host`, which then needs no passphrase for a TPM-sealed identity; `remove --wipe` erases the
identity too (0071). A machine with `services.starmole.sign_in` gets its starmole certificate by
itself, its host key vouching for its node key at an auth service that checks the fleet's
repository (`wrath machines sign-in`, which starmole runs on both sides), so `reset --install`
has base install what the machine ran and nobody finishes it.

## Output and the API

- Human output by default. `--json` gives the same thing as data, with a schema per command.
  `status --json` and `plan --json` carry a `format` number and are a contract: fields can be
  added within a format, and anything renamed, removed or changing meaning takes a new one
  (`docs/reference/json.md`). `status --json` prints what it knows about the machine even when
  the configuration can't be read.
- Builds show a line each as they start. On a terminal that line stays up to date with the
  build's time and latest output, and ends as `built NAME 42s`. `-v` shows everything each build
  prints. Each build's full output is kept in `build/work/logs/NAME.log` either way.
- Exit codes: 0 for success, 1 for errors. `plan --exit-code`, returning 2 when there are
  changes, is planned but not built.
- `apply` asks before switching unless `-y`. Without a terminal, it refuses rather than
  guessing.
- `wrath options --editor` has an editor complete, check and explain a configuration's TOML. It
  writes the options as JSON Schemas to `.wrath-schema`, which version control leaves out, and
  names each file's in its first line, `#:schema ./.wrath-schema/config.json`. An editor running a
  TOML language server such as taplo reads them from there, wherever it was opened. Once set up,
  `check` and `update` keep the schemas at what the configuration's grapes has. A fresh checkout
  runs it again. Nothing is written for editors until it's asked for.
- `wrath options --schema` prints a schema instead: of the whole configuration, of a file in
  `users/` with `users.john`, or of `wrath.toml` with `--project`.

- Each command is a call on a library, and later on a local daemon. The CLI, a GUI installer,
  editor plugins and a remote API all use the same calls.

## For contributors

The commands that only make sense in this repository move under `wrath dev`: `dev test`
(running scenarios, module cases and the acceptance suite).

`dev docs` writes the reference pages in `docs/reference` from the code, and `--check` fails
when they're out of date. `dev lint` records what each recipe's style makes where its lock is
behind (`--locked` fails instead, for CI), and points out recipe files that aren't where they go
and a target written in recipes where a placeholder says it; with `--redundant [PKG...]` it lists
dependencies another one brings, for information. `dev outdated` compares recipes with upstream releases, `dev repro
[PKG...]` builds packages a second time and says which differ, and `dev seed
check|pack|addresses` works on the seed.

`dev test DIR` checks each configuration in `DIR`. One with an `expected/` directory renders:
each file there must be what the configuration writes at that path, with units under
`etc/systemd/system/` and a user's files under `home/NAME/`. Any other case is a bad
configuration whose errors must match its `expected-error.txt`. `--bless` writes what they
actually give. The modules' own cases are in `modules/tests/`; start one with empty files at the
paths to check, then bless and review them.

## What's built

Built: `-C` and the system default, `status`, `plan`, `apply` (asking first), `try`, `keep`,
`history`, `rollback`, `clean`, `build`, `apply PATH`, `run`, `shell`, `add`, `remove`,
`update`, `check`, `install`, `why` for options, files and packages, `options`,
`secret`, the `dev` commands, `--json` for `plan`, `status`, `history` and `update --list`, and
`--role` for configurations with `roles/`, which defaults to the machine's role from install or
`machines.toml`. `apply` and `try` check `[machine.requires]` first, except for a system built
elsewhere (`apply PATH`), which shows its plan and asks but whose requirements aren't recorded
yet. Projects: found from the current directory, with `shell`, `up`, `run`, `add`, `remove`,
`check`, `update` and `why`, and `wrath.local.lock` for what only `wrath.local.toml` adds.

A home of its own, `home.toml` in `~/.config/wrath`: `plan`, `apply`, `add`, `remove`, `status`,
`history` and `rollback`, built through the agent where the store isn't writable. A home
uses the system's version of grapes and of each source both declare, unless the home's
`[sources.NAME]` says `follow_system = false`. A home's
secrets decrypt with its own key on each machine, which `wrath secret recipients` prints. `sudo wrath
setup` sets up other Linux for homes: the store, wrath at `/wrath/bin/wrath`, the agent with
`/etc/wrath/agent.json` naming who may use it and the caches it fetches from, and the home's `bin`
on `PATH`; `--remove` and `--single-user`. Not yet: a home's `from`, roles, and a release to
unpack wrath into the store before setup.

Not yet: versions (`jq@1.7`), `info`, `update PKG`, `plan --exit-code`, and `--json`
elsewhere.
`clean` lists the generations it removes rather than estimating the space first, and says what it
freed afterwards.

## Open questions

- How a machine builds what it needs, or fetches it built, without a checkout.
- Whether `update PKG` moving one package without moving grapes is worth what it costs: that
  package then comes from a different version of grapes than the rest.
- How long `try` waits by default, and whether it rolls back when the machine loses the network.
