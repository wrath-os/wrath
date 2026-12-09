# Projects

A project is a `wrath.toml` in a repository. It says which packages the project needs, which
environment variables to set and which services to run while you work on it. Same TOML, same
package names, same lock as a machine's configuration, just smaller: everyone who works on the
project gets the same tools at the same versions.

Something like:

```toml
# wrath.toml
packages = ["go", "sqlite", "just"]

[environment]
DATABASE = "app.db"

[services.seed]
command = ["sqlite3", "app.db", ".read seed.sql"]
ready = "exit"

[services.web]
command = ["go", "run", "."]
needs = ["seed"]
ready = "tcp:8080"
```

A variable can use others as `$NAME` or `${NAME}`, read from the environment you run wrath in,
and `$WRATH_PROJECT` is the project's directory, so `GRAPES = "$WRATH_PROJECT/../grapes"` names
the same checkout from anywhere in the project.

Any wrath command run from inside the project, or a directory below it, acts on the project
instead of the machine. The first line of output says so:

```console
$ wrath check
project myapp
no errors: 14 options, 3 packages, ...
```

## A shell with the project's tools

```sh
wrath shell
```

That starts your shell with the project's packages first on `PATH` and `XDG_DATA_DIRS`, and its
environment set, and tells you what it hides from your own setup (a different `go`, say). `exit`
and you're back. Nothing gets installed. `wrath shell ripgrep` adds a package on top, just for
that shell, and `wrath shell -- cargo test` runs one command with it all instead of a shell.

`wrath run` works too: `wrath run jq -- --version` runs a package's program, in the project
if that's where you are.

## Scripts

Commands of the project's own go under `[scripts]`, each run by `/bin/sh` with its arguments in
`"$@"`:

```toml
[scripts]
check = "giant check \"$@\""
seed = "psql \"$DATABASE_URL\" -f db/seed.sql"
```

They're first on the project's `PATH`, so `check` works in any shell, in your editor and for an
agent, and nowhere outside the project. A script runs like any program: a `cd` or `export` in it
doesn't change the shell you ran it from.

## The environment without asking for it

Your own shell picks up the project's environment when you `cd` into it, and drops it when you
leave. On a wrath machine, fish, Nushell, bash and zsh (with `programs.zsh`) already have the
hook. Otherwise, add it to your shell's startup file once:

| Shell   | Startup file                     | Add                                             |
| ------- | -------------------------------- | ----------------------------------------------- |
| bash    | `~/.bashrc`                      | `eval "$(wrath shell --hook bash)"`             |
| zsh     | `~/.zshrc`                       | `eval "$(wrath shell --hook zsh)"`              |
| fish    | `~/.config/fish/config.fish`     | `wrath shell --hook fish \| source`             |
| nushell | a file in your autoload dir      | the output of `wrath shell --hook nu`           |
| elvish  | `~/.config/elvish/rc.elv`        | the output of `wrath shell --hook elvish`       |
| xonsh   | `~/.xonshrc`                     | the output of `wrath shell --hook xonsh`        |

A project you cloned doesn't put its programs ahead of yours until you say so, once, in it:

```console
$ wrath shell --allow
allowed myapp, with code from grapes (github:wrath-os/grapes)
```

wrath asks again if the project later takes code from somewhere new. `wrath shell --revoke`
takes it back.

Your prompt never waits for a build. The first time, or after you change `wrath.toml`, the
packages are built or fetched in the background, and you keep the environment you had meanwhile:

```console
wrath: myapp changed; building its environment in the background
$ cargo test
...
wrath: myapp's environment is ready: 4 packages, 2 scripts
```

The new environment arrives at the next prompt after it's ready, never under a running command.
If the build fails you keep the last one, and `wrath shell` shows the whole error.
`wrath shell --status` prints one short line for your prompt, such as `⟳ myapp` while it builds.

### Programs for everything else

An editor you start from a launcher, the language server it starts, a script some other tool
runs: none of them has a prompt for a hook. They get the project's programs from shims, small
scripts in `~/.local/share/wrath/shims`, which a wrath machine puts last on everyone's `PATH`.
Each allowed project's programs and scripts get one. Running `cargo` through its shim in your
project runs the project's `cargo` with the project's variables; anywhere else it runs the next
`cargo` on your `PATH`.

So Helix opened from the launcher on a file in your project starts the project's
`rust-analyzer`. Being last on the `PATH`, a shim never replaces a program your machine has
itself, and the shell around it doesn't get the project's variables: that's the hook's part.

This, and the hook, need the store at `/wrath/store`, as on a wrath machine. Elsewhere, use
`wrath shell`.

### Editors and agents

`wrath shell --export json` prints what to change for the project's environment, as data, without
waiting: the variables to set, those to unset as `null`, and a message when there's news. An
editor that loads environments per folder can read it.

For Claude Code, a session-start hook in its settings makes every command it runs pick up the
project it's in:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "echo 'eval \"$(wrath shell --export posix)\"' >> \"$CLAUDE_ENV_FILE\""
          }
        ]
      }
    ]
  }
}
```

## Services

```sh
wrath up
```

That runs the project's services in dependency order until you stop it with `Ctrl-c`. Above,
`seed` runs to completion first (`ready = "exit"`), and `web` starts once it has. `ready` can
also be `tcp:PORT`, which waits until something listens there, or `started`, the default.

Under the hood `wrath up` uses [process-compose](https://github.com/F1bonacc1/process-compose),
which is a really good tool for exactly this. A service that isn't meant to start on its own
gets `autostart = false`.

## Your own additions

Sometimes you want something in the project that nobody else on it needs, like your favourite
debugger. Put it in `wrath.local.toml` next to `wrath.toml` and keep that file out of git:

```toml
# wrath.local.toml
packages = ["lazygit"]
```

What it adds gets pinned in its own `wrath.local.lock`, so the shared lock stays the same for
everyone.

## Modules of your own

When a project needs more than a list, such as a database set up the same way in every
checkout, or a variable taken from a file the project already has, write a module for it. A
project's modules go in `wrath/` next to `wrath.toml`, and they're written like any other
[module](modules.md), saying they're for projects:

```python
# wrath/toolchain.star
def render(ctx: Context) -> None:
    text = ctx.project_file("rust-toolchain.toml")
    channel = "stable"
    if text:
        for line in text.splitlines():
            if line.startswith("channel"):
                channel = line.split("=")[1].strip().strip('"')
    ctx.set("environment.RUST_CHANNEL", channel)

module(
    name = "toolchain",
    options = {},
    render = render,
    configurations = ["project"],
)
```

`ctx.project_file` reads a file in the project, or gives `None` when there's no such file. A
module can't read anything outside the project, and the project is evaluated afresh for every
command, so editing the file changes the next shell.

Modules can also come from elsewhere: other directories in the project, and repositories your
projects share, declared as sources. `modules` lists them all:

```toml
modules = [
  "wrath",                                  # this project's own
  { source = "team" },                      # every module for projects in team's modules/
  { source = "infra", only = ["minio"] },   # just this one
]

[sources.team]
url = "github:acme/wrath-modules"

[sources.infra]
url = "github:acme/infra-modules"
```

Without `modules`, a project takes `wrath/` when it has one. A module goes by where it comes
from, such as `wrath/toolchain` or `team:postgres`. The options it declares don't: you write
`[postgres]` whichever repository the module is in. When two modules declare the same option,
wrath says which two, and `only` picks one.

## Locking

Projects have a `wrath.lock` like machines do. `wrath check` pins anything new, and
`wrath update` moves the pins forward. Commit it, and everyone on the project gets the same
versions of everything.

## What's not there yet

- Building the project itself. Projects describe the tools around your code, and building the
  code is up to your own build tool for now.
- Grapes gives projects a handful of modules (packages, environment, services). Most of what
  machines have, like `files`, isn't there for projects.
