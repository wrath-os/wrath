# 0055: A project's own modules

Status: proposed, 2026-12-09.

## Context

A project's `wrath.toml` is plain data: packages, environment and services. That covers a
shell and a few processes. It doesn't cover what projects keep wanting next:

- the toolchain version read from a file the project already has (`rust-toolchain.toml`,
  `.nvmrc`, `go.mod`), instead of written twice;
- a database or object store set up the same way in every checkout: package, data directory,
  an init step, variables pointing at it, a readiness check;
- a team's setup shared across its repositories.

The alternatives are a project file that is itself a program, or project-only keys in the core
for each case. Making the project file a program is what devenv does with Nix: the language is
there when you need it, but every project becomes a small codebase, nothing can read or edit
the file without evaluating it, and errors stop pointing at a line anyone wrote. wrath's tools
already depend on reading `wrath.toml` as data: `wrath shell`, the plan, the lock, and later an
environment manifest other build tools read.

Machines solve the same problem with modules: TOML says what you want, Starlark modules turn it
into the model. Modules already say which configurations they're for (`configurations =
["project"]`), and `environment` and `project-services` are project-only today. A project
can't bring modules of its own, though, and a system can only through a platform in a source.

A project's services also differ from a machine's. A machine's are long-lived systemd units
with users, sandboxing and boot ordering. A project's are processes `wrath up` runs in the
foreground through process-compose, written in the shape a home's user services use, and gone
when you stop. One abstraction over both would be the thin subset with escape hatches on each
side.

## Decision

### `wrath.toml` stays data

The project file stays TOML: packages, variables, services and options of modules. Anything
dynamic goes in a module.

### Where a project's modules come from

A project's own modules are `.star` files in a `wrath/` directory beside `wrath.toml`, with
shared code in `wrath/lib/`. They're committed with the project. `.wrath/` stays what it is,
local state nobody commits.

A project can also take modules from other places: directories in the project, and sources,
the git repositories a configuration already names, pinned in the lock and moved with
`wrath update`. A team's modules then live in one repository its projects share. `modules` in
`wrath.toml` lists them all:

```toml
[sources.team]
url = "github:acme/wrath-modules"

[sources.infra]
url = "github:acme/infra-modules"

modules = [
  "wrath",                                    # this project's own directory
  { source = "team" },                        # all of team's project modules
  { source = "infra", only = ["minio"] },     # just this one
]
```

Without `modules`, a project takes `wrath/` if it has one. A source's modules are the `.star`
files in its `modules/` directory that are for projects; its other modules, for systems or
homes, are left out without an error.

### Namespaced by where they come from, options stay global

A module is known by where it comes from and its name, `team:postgres` or `wrath/postgres`, in
errors and the plan; grapes' modules keep their bare names. `load("lib/service.star")`
resolves inside the module's own source or directory, so two sources can both have a
`lib/service.star` without seeing each other's.

Options aren't namespaced: `[postgres]` stays `[postgres]` wherever its module lives, so moving
a module from a team's repository into grapes changes no project's TOML. Two modules declaring
the same option is an error that names both, and `only` settles it. Nothing takes precedence
over anything else: which module you get never depends on order, and an update to a source
can't quietly stop applying.

They load alongside the modules grapes gives projects, under the same rules: writing to an
option nothing declares is an error. A teammate's change to a module shows as what it changes
in the project's model; a source's modules change only when its pin moves.

### Modules are for one kind of configuration

A module's `configurations` says which of system, home and project it's for, and a project's
own modules must say `project`, and a source's other modules are left out. Nothing
half-works: an option of a system module is unknown in `wrath.toml`, and the error names the
module and what it's for.

A project module produces a project's things: packages, variables and `services` entries that
`wrath up` runs. A development `postgres` for projects adds the package, sets `PGDATA` and
`DATABASE_URL`, and writes an init service and a server with `ready = "tcp:5432"`. A server's
`postgres` for systems is a different module that may share code with it through a `lib/` file.
Grapes ships both where both are wanted.

### Reading the project's files

A project module may read files from the project with `ctx.project_file(PATH)`, a path inside
the project, or gets `None` when there's no such file. The project is evaluated afresh for every
command, so a change to a file it reads shows in the next shell. Evaluation stays pure: same
files, same shell.
Modules still can't list directories, run programs or see anything outside the project.

### Order of work

1. Project modules from `wrath/`, other directories and sources, with `only`, the kind check
   and names that say where each comes from.
2. `ctx.project_file`.
3. Grapes modules for the common cases, starting with toolchains read from their own files and
   a development `postgres`, so most projects never write Starlark.

## In the core, and outside it

The core gains reading `modules`, loading from directories and sources with the kind check and
`only`, and `ctx.project_file`: a few hundred lines. Everything per-language or
per-service lives in grapes or in the project.

## Consequences

- A one-off need costs a module file instead of an inline expression. Repeated tricks move to
  grapes, where everyone gets them.
- `wrath.toml` stays something `wrath`, editors and other tools can read and edit as data.
- Errors keep pointing at TOML, or at a line in a module with its file named.

## Rejected

- Starlark in the project file itself, or a `wrath.star` in place of `wrath.toml`: the reasons
  in Context.
- One `services` model shared by systems and projects: the subset problem above.
- `modules/` beside `wrath.toml`: too likely to clash with the project's own directories.
- Modules in `.wrath/`: it's local state and gitignored.
- Options namespaced by source (`[team.postgres]`): a project's TOML would change whenever a
  module moved.
- Precedence between sources: order would decide which module applies.

## Open

- Whether homes get their own modules the same way. A home is built through the agent, as root,
  so evaluating a user's own Starlark there needs its own look.
