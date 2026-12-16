# 0065: Several versions of a package

Status: proposed, 2026-12-16.

## Context

Projects pin their toolchains. The ones we work in ask for Go 1.26 and 1.27, Node 22 and 24,
Python 3.12, kustomize 5.3 and 5.7 (5.8 regressed), and kubectl from 1.29 to 1.36. Grapes has
one version of each, except where a second one got a name of its own: `kubectl-1.35`,
`kubelet-1.35`, `kubernetes-control-plane-1.35` and `ocaml-4`. The Kubernetes module has a
`versioned()` helper to put those names together again.

0017 planned `jq@1.7` as the recipe from the newest version of grapes that had jq 1.7, and 0049
planned one package per maintained line of node and python. The CLI refuses `@` today, pointing
at a version index that doesn't exist. This decision says how both work and how they meet.

### Why Nix has package sets per version

Nix ships `python312Packages`, `python313Packages` and so on, one set of libraries per
interpreter, and the same for GHC, OCaml, Lua and Perl. A Python library installs into
`lib/python3.12/site-packages` and its C extensions are built for one interpreter's ABI, so a
library built for 3.13 can't be used by 3.12. Nix also builds a project's dependencies itself:
`python312.withPackages (ps: [ps.numpy])` is how a Nix developer gets numpy, so every library
anyone might want has to exist for every interpreter they might use. Most of those sets are
evaluated but never built by its CI; they're there so the one you ask for can be.

We don't need that, because 0049 already chose differently:

- A project's dependencies come from its own lock and its own tools (`uv sync`, `pnpm install`),
  into the project. They're built for whichever interpreter the project picked, by uv or pnpm.
- A program packaged from npm or Python (a language server, a CLI) carries its dependencies
  from its own lock through a style. Nothing is shared between programs, so there's no set to
  keep in step.

What's left are the few libraries grapes builds for other recipes (pygobject, pycairo, pyyaml,
jinja2, markupsafe). They're built for the default line only.

What we give up: a library built by grapes for a line that isn't the default, such as pygobject
for Python 3.12. A program that needs that names the line in its recipe and its libraries are
built for it there. A project that needs it gets it from PyPI, as on any distribution.

## Decision

### `name@version` picks a version

A version is picked with `@`: a line, `node@22`, `python3@3.12`, `kubectl@1.35`, or a version
from history, `kustomize@5.7.1`. A version from history is a prefix that ends at a dot and
matches the newest version starting with it, so `node@2` never matches 22. A bare name is the
package's default. There are no ranges and nothing that solves for versions.

It's written the same in a configuration, a project's `wrath.toml`, a recipe's `deps`, a module's
`ctx.package` and on the command line.

### Lines grapes keeps

A recipe file can hold one `[[package]]` per maintained line, all with the same `id`. The newest
one is the default unless another says `default = true`. Every other line says the series it
keeps to with `track`, which update checks already stay on, and that names it: `track = "22."`
is `node@22`. These lines are built and cached like everything in grapes, and get their updates
and fixes the same way.

```toml
[[package]]
id = "node"
version = "26.2.0"

[[package]]
id = "node"
version = "22.21.0"
track = "22."
```

Lines are for toolchains and servers people pin, and only those upstream still supports:

- node: the maintained LTS lines and the current one.
- python3: the minors upstream still fixes that projects ask for, 3.12 to 3.15 today.
- go: the two Go supports.
- kubectl, kubelet and the control plane: the three minors Kubernetes supports.
- openjdk: the LTS releases still supported. postgresql: added when someone needs an older major.

Everything else has one version.

### Versions from history

A version grapes no longer keeps comes from its history. When a recipe's version changes, grapes
appends the old version and the grapes revision that last had it to `versions.toml` in its root.
Reviewed like any change, and no service to run.

`kustomize@5.7` that isn't a line today finds the newest revision listed for 5.7 and builds the
recipe from that revision of grapes. The store is content-addressed, so whatever comes out the
same as what you have is shared, and it costs only what differs. It's cached only if someone
pushed it.

The plan says where it came from and that it no longer gets fixes:

```console
+ kustomize 5.7.1  from grapes 1d06008 (2026-10-30), no longer updated
```

Lines are looked at first, then history. `node@22` is a line as long as grapes keeps it, then
history afterwards, without anything in the configuration changing.

### Defaults move, the lock doesn't

The lock keeps the version a bare name resolved to. When grapes moves `node`'s default from 24
to 26, nothing changes until `wrath update`, and its plan says `node 24.11.1 → 26.2.0`. A
project that wants to stay writes `node@24`.

A recipe that depends on a bare name builds against the default, and is built again when the
default moves, as it is today when a dependency changes. A recipe that needs a line says so in
`deps`.

### One line per environment

Different packages can depend on different lines of the same package: they're separate store
paths. An environment, though, names one line of a package: `node@22` and `node@24` in the same
`packages` would both put `bin/node` there. That's an error pointing at the TOML.

### Toolchains that fetch themselves

Go downloads a newer toolchain when `go.mod` asks for one. grapes' go sets `GOTOOLCHAIN=local`
in its own `go.env`, so the version comes from the configuration, and go says which version the
module needs.

## Order

1. `@` in references, lines in recipe files, `default`, and the lock and plan showing the
   version. The CLI no longer refuses `@`.
2. `kubectl-1.35`, `kubelet-1.35`, `kubernetes-control-plane-1.35` and `ocaml-4` become lines;
   the Kubernetes module's `versioned()` goes.
3. Lines for go, python3 and node. node 22 and 24 wait on building node from source (0049).
4. `versions.toml` and versions from history, with a scenario that asks for one.

## Rejected

- A name per version (`kubectl-1.35`). The names multiply, `search` lists each, and modules
  rebuild names from versions.
- Package sets per line, as Nix has. See Context.
- Version ranges and a solver. A prefix is enough to pin a line, and the lock pins the rest.
- Finding old versions by walking grapes' history when asked. A user's grapes is an archive at a
  revision, without history, and walking it would be slow.
- Letting toolchains download themselves (GOTOOLCHAIN, mise-style shims). The version would come
  from outside the lock.

## Open

- Whether lines past their end of life drop out of grapes at once or after a grace period.
- Whether `search` shows the lines of a package and the versions in history.

## Built so far

- Lines in recipe files, named by `track`, and `name@line` wherever a package is named
  (2026-12-16). kubectl, kubelet, the control plane and kube-proxy 1.35 and 1.36 are lines of
  `kubectl.toml`, and `ocaml-4` is `ocaml@4`. A line's store name is the package's, such as
  `kubectl-1.35.12`.
- A line grapes doesn't keep is an error naming the ones it does.
- Lines of go (1.26), python3 (3.12, 3.14, 3.15) and node (22, 24, built from source), the same
  night. The defaults stay where they were, python3 at 3.13 with `default = true`, so nothing
  built with them changes; moving them is a rebuild of its own. go sets `GOTOOLCHAIN=local` in
  its `go.env`, which covers shells, projects and builds without wrath knowing about Go.
  `search` lists each line.
- Not yet: refusing two lines of a package in one environment, and the plan naming the version a
  bare name moves to.
