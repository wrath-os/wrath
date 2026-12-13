# Writing modules

A module declares options and turns their values into a system: files, units, packages, users.
Everything you set in TOML is read by some module. `[services.ssh]` is the ssh module's,
`[users.*]` the users module's, and so on.

Modules are written in [Starlark](https://github.com/bazelbuild/starlark), which is basically a
small, deterministic Python: no imports beyond `load`, no I/O, no clocks. Modules also have type
annotations, and wrath checks them when it loads them, so a typo in a module shows up as an
error with a line number instead of a mystery later.

The built-in modules live in [grapes](https://github.com/wrath-os/grapes), in `modules/`. To
bring your own, or to build something quite different, a system builds on a platform of your
own (see Platforms below).

## A small one

Here's a complete module, which writes `/etc/motd`:

```python
# modules/motd.star
# The message of the day, shown when someone logs in on a console or over SSH.

def render(ctx: Context) -> None:
    cfg = ctx.read("motd")
    if not cfg["text"].strip():
        ctx.error("motd.text", "an empty message of the day: turn `motd` off instead")
    text = [cfg["text"]]
    if cfg["show_hostname"]:
        text.insert(0, "Welcome to " + ctx.read("system.hostname"))
    ctx.file("/etc/motd", lines(text))

module(
    name = "motd",
    options = {
        "motd": types.record(
            text = option(types.str, required = True, doc = "What to show."),
            show_hostname = option(types.bool, default = True),
        ),
    },
    enable = False,
    render = render,
)
```

And using it:

```toml
[motd]
enable = true
text = "Be nice."
```

`enable = False` gives the module a `motd.enable` option that's off by default, and `render`
only runs when it's on. A module that should always run leaves `enable` out.

## Options

`options` maps dotted names to types. Each `option(...)` has a type and optionally a `default`,
`doc`, `required = True` or `optional = True`:

| Type | Holds |
|---|---|
| `types.str`, `types.int`, `types.bool` | what you'd expect |
| `types.path`, `types.port` | a path, a port number |
| `types.range(1, 10)` | an integer in that range |
| `types.one_of(["a", "b"])` | one of those strings |
| `types.list(t)` | a list where one value wins as a whole |
| `types.set(t)` | a list merged from every file that sets it, sorted, without duplicates |
| `types.ordered(t)` | named items placed with `before` and `after` anchors |
| `types.map(t)` | named entries the configuration picks, like `services.nginx.<name>` |
| `types.record(...)` | a table with these fields |
| `types.freeform` | anything, for settings passed straight through to a program |

The type decides how values from several files combine. Two files setting a `str` to different
values is an error, a `set` gets both files' items, and so on. `doc` shows up in
`wrath options`, so write one for anything that isn't obvious from its name.

`user_options` declares options every user has, under `users.<name>`. The ssh module uses it for
`authorized_keys`.

## Rendering

`render(ctx)` reads options and says what the system gets. The things you'll use most:

| Call | Does |
|---|---|
| `ctx.read("services.ssh")` | an option's value, or a dict of everything under it |
| `ctx.file(path, text, mode)` | a file in `/etc`, or with `user =`, in a home |
| `ctx.unit(name, sections, restart_on = [...])` | a systemd unit, restarted when the listed files change |
| `ctx.package("jq")` | a package on the system, or with `user =`, for one user |
| `ctx.set(option, value)` | sets another module's option |
| `ctx.default(option, value)` | the same, but anything in the configuration wins |
| `ctx.error(option, message)` | stops with an error pointing at where the option is set |
| `ctx.warn(option, message)` | the same as a warning, and the render goes on |
| `ctx.wrapper(name, source = ...)` | a setuid copy in `/run/wrath/wrappers/bin` |
| `ctx.secret(name, ...)` | a secret decrypted on the machine |
| `ctx.command(name, run = ...)` | a command for `wrath`, see below |
| `ctx.guard(units, before = ...)` | a say before those units are restarted, see below |

`formats.json`, `formats.toml` and `formats.systemd` turn a dict into a file's text, and
`lines([...])` joins lines with a newline after each.

wrath works out which options a module sets from its `ctx.set`, `ctx.default` and `ctx.remove`
calls, before anything runs. That's how it knows to run the ssh module before the firewall module
reads `allowed_tcp_ports`, so there's never a question of which module ran first. For that, the
context is always written `ctx: Context`, and an option's path is written where it's set, at
least its start: `"security.pam.services." + name` sets something under
`security.pam.services`.

Fields taken from what `ctx.read` returns are checked the same way. In the motd module above,
`cfg["txet"]` is an error when the module loads, even with motd off, because `motd` has no such
field. That works for a read with a literal path, indexed with literal keys or `.get("key")`,
directly or through a name assigned once.

### Commands

A module can add a command to `wrath`, for something a person does now and then that belongs
next to the module's options. The restic module adds `wrath backup now`:

```python
ctx.command(
    "backup now",
    run = "restic/now.sh",
    uses = ["jq", "systemd"],
    input = {"backups": sorted(backups.keys())},
    root = True,
    operation = True,
    doc = "Run the backups now, or only those named, and wait for them to end.",
)
```

`run` is a script beside the module, starting with `#!`. It runs with a `PATH` of only the
packages in `uses`, so what it calls is what it lists, on every machine. `input` is what the
module read, as JSON in the file `$WRATH_INPUT` names, so the script never parses the
configuration. Everything after the command's name on the command line goes to the script.

`root` says it needs root: without it, `wrath` says to use sudo and runs nothing. `doc` is the line
`wrath --help` shows. A command can't start with one of wrath's own commands, and two modules
can't add the same one.

The machine's agent runs a command for a caller whose rule allows `command:backup now`, with the
arguments as a list that never goes through a shell. `operation = True` runs it the way agent
switches run: in a unit of its own, which a dropped connection doesn't stop. From another machine
that's `wrath --host web-1 backup now`.

Units can run a module's commands too, as `ExecStart = "/run/system/bin/wrath backup now"`, for
what depends on the machine or the moment and can't be in a file the module writes.

### A say before a switch

A module whose service can't be restarted at any moment can have a say first. This one waits until
the other database servers have caught up:

```python
ctx.guard(["db.service"], before = "db hand-over", after = "db take-back")
```

`before` and `after` are commands the module adds. wrath runs `before` when a switch is about to
stop or restart one of the units, and when it's about to reboot the machine for an automatic
upgrade. Nothing has changed yet, and how the command exits decides what happens:

- 0 goes on.
- 75 waits. `wrath apply` asks again every ten seconds, and an automatic upgrade every two minutes.
- Anything else stops the switch.

The last line it prints is the reason, which `wrath apply` and `wrath status` show. What it writes
to stderr shows as it's written, for a step that takes a while. It's the new system's command that
runs, with the new system's path in `WRATH_SYSTEM`, the units in `WRATH_UNITS`, and `WRATH_REBOOT`
set to `yes` before a reboot.

`after` runs when the switch is done. After a reboot nothing runs it, so a module that needs that
has a unit do it at boot. `after` also runs when this guard said yes and another one then didn't, so
it should do no harm when nothing was switched.

Guards are for switches: a rollback, and a `try` that ends, go ahead without asking. So does
`wrath apply --no-guards`, for when what a guard waits for won't come back.

### Saying how it is

A service that knows more than whether it runs can say so, in a file named for its kind of status:

```python
ctx.unit("backup-report.service", {"Service": {
    "Type": "oneshot",
    "ExecStart": "/run/system/bin/wrath backup report",
    "RuntimeDirectory": "wrath/status/backups",
    "RuntimeDirectoryPreserve": True,
}})
```

It writes `status.json` in `$RUNTIME_DIRECTORY`, which systemd makes, best as another file moved
into place:

```json
{"healthy": true, "message": "3 backups, the last one an hour ago", "every": 3600}
```

`wrath status` shows the message, and the machine's agent gives the whole file, with whatever else
is in it, to callers whose rule allows `get:backups`. The starmole console shows it to them too.
`every` is how many seconds apart it's written: when it's three times that old, wrath says nothing
has been heard, so a report that stopped doesn't pass for good news.

### Secrets nobody has to make up

A module whose secrets could be anything, such as a password two services share, can say how to
make them:

```python
ctx.generate(["db-password"], run = "db/password.sh", uses = ["openssl"])
```

```sh
#!/bin/sh
openssl rand -hex 32 > db-password
```

`wrath secret generate` runs the script for whoever edits the configuration, in an empty directory,
when none of the secrets it names has a file yet, and encrypts what it wrote. The script gets
`uses` and `input` as a command does. Secrets that belong together, like a key and its certificate,
go in one call.

Shared code goes in `modules/lib/` and is loaded like so:

```python
load("lib/pam.star", "unix_stacks")
```

## Errors

Use `ctx.error` rather than `fail()` when the problem is in what someone wrote. It points at the
line in their TOML:

```text
error: an empty message of the day: turn `motd` off instead
 --> /etc/wrath/system.toml:6:8
  |
6 | text = "  "
  |        ^^^^ `motd.text` is set here
  = reported by modules/motd.star
```

`ctx.warn` points the same way without stopping, for something that works but may not be what
they meant, such as handing out more access than they need to. `plan`, `check`, `build` and
`apply` show it.

## Testing

A module's tests are configurations with the files they should produce. Make a directory under
`modules/tests/`, with a `system.toml` and an empty file for every path you want checked:

```text
modules/tests/motd/
├── system.toml
└── expected/etc/motd
```

Run it, look at what it says, and bless it when it's right:

```console
$ wrath dev test modules/tests
FAIL  motd: etc/motd differs
      expected:
      actual:
        Welcome to box
        Be nice.
$ wrath dev test modules/tests --bless
$ wrath dev test modules/tests
PASS  motd
```

Units go under `expected/etc/systemd/system/`, and a user's files under `expected/home/NAME/`.
Bad configurations work the same way, with an `expected-error.txt` instead, and
`wrath dev test fixtures/bad-configs` checks that each still fails with the same error.

## Platforms

Every system builds on a platform, a set of modules. Unless it says otherwise, that's grapes':
the modules a wrath system is made of. You don't need to declare grapes: your lock pins it the
first time it's read, `wrath update grapes` moves it forward, and a rollback takes it back. To
build from a checkout of grapes for one command, give it with `--source grapes=DIR`. A platform
of your own lives in a source, with a `platform.toml` that lists its modules:

```toml
# platform.toml, in the acme source
modules = ["modules"]                       # acme's own, in modules/
from-grapes = ["dbus", "polkit", "users"]  # grapes' modules acme keeps
```

A system chooses it in the file it starts from, `system.toml` or a role's file:

```toml
platform = { source = "acme" }

[sources.acme]
url = "github:acme/platform"
```

A source on GitHub can be a private repository: wrath reads it with a token from `GH_TOKEN` or
`GITHUB_TOKEN`, or the one `gh auth login` keeps, and sends it only to GitHub's API.

A platform of your own changes only the modules: packages still come from grapes' recipes, so
something built your own way still gets the same packages, and ones you add with recipes of your
own.

A module is in the system because the platform lists it, so leaving one of ours out is leaving it
off the list. Two modules declaring the same option is an error, and so is a module writing to an
option nothing on the platform declares, such as `ssh` opening a firewall port on a platform
without `firewall`. The lock pins the platform's source like any other, and the plan shows when a
system moves to another platform.

## Reading more

The built-in modules are the best examples. `ssh.star`, `greetd.star` and `syncthing.star` are
short and cover most of the above. [The module API](reference/module-api.md) lists every call
and [Options](https://github.com/wrath-os/grapes/blob/main/docs/reference/options.md) every
option the built-in modules declare.
