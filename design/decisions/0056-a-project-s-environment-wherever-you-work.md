# 0056: A project's environment wherever you work

Status: proposed, 2026-12-09.

## Context

`wrath shell` starts a shell with a project's packages and variables. That's enough when you
think to run it, and it misses everything else:

- the shell you already have open, which should pick the project up when you `cd` into it and
  drop it when you leave, in whichever shell that is: bash, zsh, fish, nushell, elvish, xonsh;
- an editor, a long-lived process whose language servers should run with the project's tools
  (greed already loads devenv and direnv environments through a provider interface);
- an agent such as Claude Code, whose commands run in fresh shells it starts itself;
- CI, systemd user units, make, an IDE's "run with" wrapper: one command, in the project's
  environment.

Two existing tools show the two ways to do the shell part. direnv changes the shell you're in:
on each prompt it evaluates `.envrc`, prints the variables to set and unset in that shell's
syntax, and keeps what it replaced so leaving restores it. devenv's hook starts a nested shell:
`cd` into a project runs `devenv shell` as a child, and `cd` out makes the child write where you
went and exit so the parent follows. devenv works that way because its environment includes
`enterShell`, a script that has to run inside the shell. The nested shell costs it a set of
workarounds (a marker variable that mustn't leak into new terminal panes, `kill` because
nushell can't `exit` from a hook, redoing fish's `cd -` history by hand) and your shell's own
variables, functions and history stay outside it.

## Decision

### The environment is data, and one command gives it

A project's environment is what its model says: its packages' programs on `PATH`, their data on
`XDG_DATA_DIRS`, its `environment` variables with `$WRATH_PROJECT` expanded. It has no scripts.
`wrath shell --export FORMAT` prints what to change in the environment it runs in to make it the
project's, without starting anything:

```json
{
  "project": "/home/ann/src/app",
  "state": "ready",
  "vars": { "PATH": "...", "XDG_DATA_DIRS": "...", "DATABASE_URL": "...", "GOFLAGS": null },
  "watch": ["/home/ann/src/app/wrath.toml", "/home/ann/src/app/rust-toolchain.toml", "..."],
  "message": null
}
```

`null` unsets a variable. `watch` is every file evaluating the project read, which the
evaluator already records, so a module reading `rust-toolchain.toml` with `ctx.project_file`
puts it there without anyone listing it, plus the cached environment, which changes when a
background build is done. `FORMAT` is `json`, or the commands to eval for POSIX shells
(`posix`) and fish (`fish`); nushell, elvish, xonsh and anything else that reads JSON takes `json`.

Everything else in this decision is a consumer of that one output.

### It answers at once, from a cache

Hooks call it at every prompt, so it must cost about a stat and a read. The last result is kept
in the project's directory under `~/.local/state/wrath/projects/` with the hashes of its `watch`
files. If they match, that's the answer (`"state": "ready"`).

### It never blocks: builds go in the background

When the watched files changed, or nothing has been built yet, `--export` starts one background
build for the project and returns straight away:

- with the last good environment and `"state": "building"`, or, the first time, no `vars` and
  `"state": "building"`;
- the build evaluates, builds or fetches the packages (through the machine's agent where the
  user can't write the store, as `wrath shell` does now), writes the new cached environment,
  and prints what it fetches and builds to its log;
- one build per project at a time, under a lock; a change while it runs starts
  another when it finishes;
- if it fails, the last good environment stays, `"state": "failed"` says so with the first line
  of the error, and the log says more. `wrath shell` in the project shows the
  whole error.

The new environment is applied at the next prompt after it's ready, never under a running
command. The hook says what happened, once:

```console
wrath: building app's environment in the background
...
wrath: app's environment is ready: 4 packages, 2 scripts
```

Progress between prompts comes from `wrath shell --status`, one short line (`⟳ app` with the
build's last line, `app`, `app failed`) for a prompt segment such as starship's custom modules.
The environment changes at the next prompt; redrawing the prompt when the build finishes, in the
shells that can, is open.

### Shells: hooks that change the shell you're in

`wrath shell --hook SHELL` prints a few lines for the shell's startup file. They use the hook
each shell has for running something before every prompt (`PROMPT_COMMAND`, `precmd`, the
`fish_prompt` event, `pre_prompt`, `before-readline`, `on_pre_prompt`), so nothing overrides
`cd`, and editing `wrath.toml` without moving is noticed too. At each prompt they run `wrath
shell --export` and apply it. The variables wrath replaced are kept in `WRATH_ENV_BEFORE`, so
leaving the project, or going into another, restores them exactly. Your shell's own variables,
functions and history stay. A hook does nothing when `WRATH_SHELL` says `wrath shell` already set
the environment, and costs a few milliseconds where there's no allowed project.

On a wrath machine nobody edits a startup file. The wrath package puts the fish hook in
`share/fish/vendor_conf.d` and the Nushell one in `share/nushell/vendor/autoload`, where those
shells read them by themselves; the system's `/etc/profile` loads the bash hook in an interactive
bash, and the zsh module writes the zsh one into the `.zshrc` it makes. A hook is inert until a
project is allowed, so trust is the switch, and there's no other. elvish and xonsh, and bash
or zsh elsewhere, take one line in the startup file.

### Scripts: a project's own commands

A project's commands that would be shell functions or aliases are scripts under `[scripts]`:

```toml
[scripts]
check = "giant check"
vm = "wrath dev test scenarios/native-switch.toml \"$@\""
```

Each is written as a `/bin/sh` script to a directory of the project's state, and that directory
comes first on the environment's `PATH`, so `check` runs in bash, nushell, greed's shell and the
agent's commands alike, and only in the project. Arguments are `"$@"`. A script runs with the
project's environment, and only changes what any program can: `cd` and `export` stay inside it.
Scripts are data like the rest: they're in the export's `PATH` and listed by `wrath shell` when it
starts.

### Trust

Going into a directory you cloned mustn't put its programs ahead of yours on `PATH`, and since
0055 a project brings Starlark and recipes from its sources. The hook loads a project only after
`wrath shell --allow` there. Trust is kept per directory with what the project brings into a
shell, as the model evaluates it: its sources, each variable with its value, and its scripts'
names. A pulled commit that adds a source, sets `LD_PRELOAD` or adds a script called `git` stops
the background build, which names what's new and asks for `--allow` again; until then the last
allowed environment stays. Changes to packages, to a script's body (which runs only when you run
it, like any file in the project) and taking things away don't ask. An untrusted project gets one
line saying how to allow it, and nothing is built. Running `wrath shell` yourself needs no trust:
you asked for it, and its scripts go to a directory of their own that the hook never uses.

Nothing wrath keeps for a project is in the project: the cache, the build's lock, log and
failure, the scripts and the links that keep the environment from being cleaned are under
`~/.local/state/wrath/projects/`, readable only by the user. A repository decides what its files
hold, so a `.wrath/env.json` or a symlink committed to it would otherwise be read as wrath's own,
or written through.

`--revoke` takes it back.

### Outside a project, nothing of it

As with devenv, a project's environment exists only inside the project. Leave it and the shell
has exactly what the machine and the home give it; nothing of any project stays on the `PATH`, as
a program, a placeholder or a variable. Several projects can pin different versions of the same
toolchain, and none of them is the machine's.

What doesn't start from a shell in the project gets the environment by asking for it: the editor
started with `wrath shell -- hx`, greed through its provider, Claude Code through its hook (below).
An editor started from a launcher has the machine's programs and none of a project's.

### Editors, agents and single commands

- greed: a `wrath` provider for `shell-environments`. Its `root` finds `wrath.toml` upward and
  checks trust; its `load` returns `vars` and `watch` from `--export json`. Language servers for
  a project root get the same variables. It's a small plugin in greed, not in wrath.
- Claude Code: a session-start hook writes `eval "$(wrath shell --export posix)"` to
  `$CLAUDE_ENV_FILE`, which Claude Code sources before each command it runs, so each command has
  the environment of the directory it runs in. Each runs in a fresh shell that keeps no state, so
  the "ready" message is left out where stderr isn't a terminal; building and failing still say
  so. It's a few lines in the docs.
- Everything else: `wrath shell -- COMMAND` runs one command in the project's environment,
  waiting for a build if there must be one, since there's no prompt to come back to.

### No `enterShell`

A project has no script that runs when its environment loads, and this decision depends on it:
an environment that is data can be applied to a shell in place, read by an editor, written to a
file for an agent and cached by hash. A script can do none of those. It would also only run
where there's an interactive shell, so the editor and the agent would get a different
environment from the terminal.

What `enterShell` does in devenv projects falls into three kinds, and each has a home here:

- Changing the shell itself (aliases, functions, completions, shell options). There's no way
  to do this for every shell from data. A project's own commands are scripts instead (below),
  which every shell, the editor and the agent can run. What they can't do is change the shell
  that runs them: `cd` or `export` in a script stays in the script.
- Changing files: creating a virtualenv, `npm install`, git hooks, local certificates, a seeded
  database. These are setup steps. A one-shot process under `[services]` with `needs` runs it
  when `wrath up` starts, and a dependency tree from a lock file is a package, built and cached
  like the rest.
- Values only known at run time: the project's directory is `$WRATH_PROJECT`; values read from
  the project's files come from modules with `ctx.project_file`. Anything else is a program's
  job when it runs.

Setup that should rerun when a file changes (`uv sync` after `uv.lock` changes) is the one case
without a home yet. It would be a step the background build runs as a subprocess outside the
shell, with its inputs watched. That stays data and keeps working for every consumer. See Open.

## In the core, and outside it

In the core: `--export` and its cache, the background build and its status, scripts, the hook
snippets for six shells, `WRATH_ENV_BEFORE`, trust, `--status` and `wrath shell -- COMMAND`.
About 800 lines with their tests, most of it the background build, the cache and the shell
templates. In grapes: a project-only `scripts` module like `environment`, the hook files in the
wrath package, and the bash and zsh hooks. Outside: the greed provider, the Claude Code hook,
prompt segments.

The hook needs the store at `/wrath/store`, where the environment's links point. On a
machine that builds into a checkout's store, the background build fails saying so, and `wrath
shell`, which runs programs in a namespace with the store in place, is the way there.

## Consequences

- One environment everywhere it's asked for: the terminal, the editor and the agent see the same
  programs.
- On a wrath machine it works with no setup beyond `wrath shell --allow` in each project.
- Outside projects nothing changes, so a script asking `command -v rustc` gets the machine's
  answer.
- An editor started from a launcher doesn't get a project's tools.
- `cd` into a project never waits on a build; the first visit says it's building and the tools
  appear when they're there.
- A project can't run anything when its environment loads. Projects that need setup say so as
  services or packages.
- A hook in a shell nobody wrote one for is about ten lines over `--export json`.

## Rejected

- A nested shell on `cd`, as devenv's hook does. It's needed only to run `enterShell`, which
  wrath doesn't have, and it loses the shell's state.
- Overriding `cd`. Every shell has a prompt hook, which also notices a project changing under
  you.
- Building in the prompt, as direnv does. A long build freezes the shell.
- Shell functions in projects. Each shell would need its own definition of each one; scripts run
  in all of them.
- Shims: a directory on everyone's `PATH` with a small script for each program any allowed
  project has, running the project's program where there is one and the machine's elsewhere.
  They were built and taken out the same day. Outside a project, `rustc` looked installed when
  it wasn't: `command -v rustc` in a build script, `which` and completion all found the shim, and
  running it failed. First on the `PATH` they'd also put every `curl` a project lists through
  wrath everywhere. A project's programs belong to the project, so its environment is only there
  inside it, and what runs outside a shell asks for it.
- A new command for this. It's all `wrath shell` (export, hook, status, allow, revoke, a command
  after `--`).
- Trusting a directory forever once allowed. A project that starts taking code from somewhere
  new should ask.
- Asking again on every change to `wrath.toml`. People stop reading prompts they see daily.

## Open

- Setup steps that rerun when their inputs change, run by the background build outside the shell.
- Whether a ready environment also sends a desktop notification when the build took long.
- Repainting the prompt when a build finishes, in shells that can (zsh, fish); now it changes at
  the next prompt.
