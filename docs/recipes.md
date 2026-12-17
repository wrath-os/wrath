# Recipes and styles

Every package comes from a recipe in `recipes/` in [grapes](https://github.com/wrath-os/grapes),
the set wrath builds from. A recipe says where the source is, what the build needs and how to
build it. Most of the time a build style writes the build script, so the recipe is mostly a list
of what's different about this project.

Each package has a file of its own under the first two letters of its name, such as
`recipes/ri/ripgrep.toml`. A family that changes together, such as gobject-introspection and its
typelibs, shares the main package's file, `recipes/go/gobject-introspection.toml`. Beside each file
is its lock, `ripgrep.lock`, and a directory with its name, `recipes/ri/ripgrep/`, holds its own
files, such as patches, which `files` names from there. `wrath dev lint` says when a file isn't
where it goes.

## A recipe

```toml
[[package]]
id = "jq"
version = "1.8.1"
description = "Command-line JSON processor"
homepage = "https://jqlang.org"
scope = "runtime"
sources = [{ url = "https://github.com/jqlang/jq/releases/download/jq-{version}/jq-{version}.tar.gz" }]
smoke = ["bin/jq --version", "echo '{\"a\":1}' | bin/jq -e .a"]

# The release carries oniguruma, the regular expression library, and builds it in.
[package.autotools]
args = ["--with-oniguruma=builtin", "--disable-docs", "--disable-static"]
```

What the fields mean:

- `id` is the package's name, what people write in `packages`. `version` goes into its store path
  and into URLs as `{version}`, and as `{series}` (`2.84` of `2.84.4`, as GNOME names its
  directories) and `{underscored}` (`3_133`, as some projects tag releases).
- `description` says what it is in a line, which `wrath search` finds it by, and `homepage` where
  its project is. Neither changes what's built, so editing them rebuilds nothing. `wrath dev
  lint` points out a recipe without a description.
- A URL names the machine it's built for as `{arch}` (`x86_64`), `{os}` (`linux`), `{target}`
  (`x86_64-linux`) or `{triple}` (`x86_64-unknown-linux-gnu`), never by writing it out, so the
  recipe works for any target. `wrath dev lint` points out a target written out. A project that
  spells targets its own way, as Go's `amd64`, says how in `arch_names`, and the URL uses
  `{arch_name}`: `arch_names = { x86_64 = "amd64", aarch64 = "arm64" }`.
- `scope` is `runtime` for anything that ends up on a machine, `tool` for things only builds use
  and `boot` for the toolchain itself.
- A build has the compilers, the C library and the usual tools (coreutils, sed, grep, make, bash
  and so on). `toolchain = "compilers"` leaves the usual tools out, for the packages they're
  built from, and `toolchain = "seed"` leaves out everything but the prebuilt compilers the
  toolchain itself starts from.
- `deps` lists what else the build needs, by id. That and the toolchain are exactly what the build
  sees in its `/usr`, nothing else.
- `sources` are downloads, or `git+URL#COMMIT` for a git commit. Each is pinned in the
  recipe's lock the first time it's fetched, so recipes never carry hashes. A second source
  goes somewhere else in the tree with `into = "subdir"`.
- `smoke` lists quick commands that should work once it's built, run from the package's
  directory. `check`, when there is one, is shell that runs the project's own tests in its build
  tree, such as `check = "make -j$NPROC check"`.

The rest are for when a package needs them:

| Field | What it's for |
|---|---|
| `script` | The build, as plain shell, when no style fits; it installs into `$DEST$PREFIX` |
| `files` | The recipe's own files, such as `["fix-crash.patch"]`, copied into the source tree |
| `sources` `into`, `file` | A second source unpacked into a subdirectory, or put there as it is |
| `runtime_deps` | Packages it needs when it runs but doesn't refer to by path, such as data it reads |
| `runs` | Programs from its `runtime_deps` it runs by name, such as `["file"]`, `"gzip/zcat"` or `"gzip/*"`: each of its programs finds exactly those first on its `PATH` |
| `whole` | One output instead of a split, for a program that finds files beside its libraries |
| `options` | What a build of it can set, read by its script as `$OPTION_<name>` (see [packages](packages.md)) |
| `track`, `hold` | The release series `wrath dev outdated` keeps to, and a version it stays below and why |
| `silent_for` | How long the build may print nothing before it's stopped, such as `"3h"` |
| `redistribute` | `false` for a program whose maker only lets people download it from them, such as Spotify: caches leave it out, each machine fetches it from the maker, and `wrath dev outdated` says when that download is gone |

A table named after a style, `[package.autotools]` here, picks the style and gives it options.
Without one, the files in the source pick it (a `meson.build` means meson, a `Cargo.toml` cargo,
and so on). A recipe can also skip styles and write `script` itself, as plain shell.

A program that finds other packages' files through a variable says so in its recipe, and every
build that has it among its dependencies gets the variable, listing those directories of all its
dependencies:

```toml
# python3's recipe
[[package.search_paths]]
variable = "PYTHONPATH"
files = ["site"]
```

So a build with python3 and jinja2 among its dependencies finds jinja2's modules without saying
where they are. `separator` sets what goes between the directories, `:` when it's left out.

## More than one version

Some packages are kept in more than one release series, because projects ask for them: Node 22
and 24 beside 26, Python 3.12 to 3.15. Each series is another `[[package]]` with the same `id` in
the same file, and every one but the default says which series it follows with `track`:

```toml
[[package]]
id = "node"
version = "26.2.0"
# ...

[[package]]
id = "node"
version = "22.24.0"
track = "22."
# ...
```

People pick one as `node@22`, anywhere a package is named. Plain `node` is the newest, unless one
entry says `default = true`, as python3 does to keep what builds with Python on 3.13 for now. A
series is worth keeping while upstream still fixes it and projects use it. Everything grapes
builds with the package uses the default.

## What the builder does for you

A recipe says how to build and install. The rest is the same for every package, whether a style
wrote the script or the recipe did, so a recipe never deals with it:

- **Paths.** Programs get wrath's loader and a run path to their libraries. After the install,
  each file's run path is cut down to the directories it loads from, and scripts' `#!` lines
  point at the interpreter in the store. A `#!` line the build can't resolve becomes
  `#!/usr/bin/env NAME`.
- **Splitting.** Libraries, headers and static libraries, and documentation go to outputs of
  their own, so what needs only the libraries doesn't pull in the rest. `.la` files go, and
  debug information is stripped.
- **What a package needs when it runs** is found by scanning its files for store paths. Nothing
  is declared for it. `runtime_deps` is only for what it uses without writing down a path.
- **The same build everywhere.** The clock is fixed (`SOURCE_DATE_EPOCH=1`), Perl and Python hash
  with a fixed seed, addresses aren't randomised, and the user, hostname, locale and time zone
  are always the same. There's no network.
- **Checks.** `--check` fails a package that installed its build logs, a program that can't find
  a library it needs, a smoke command that fails, or a package that refers to the prebuilt
  compilers the toolchain starts from.

## What the lock holds

Beside each recipe file is a lock, which wrath writes and nobody edits. For each package it pins
every source by its hash and records what the package's style made:

```toml
[jq]
style = "autotools"
record = "84d739dc..."   # the script, and the sources and dependencies the style added
from = "bddf18a9..."     # the style's code and the recipe it read
deps = []                # what the style added to the recipe's own `deps`, such as `rust-bin`

[[jq.sources]]
url = "https://github.com/jqlang/jq/releases/download/jq-1.8.1/jq-1.8.1.tar.gz"
hash = "2be64e7129cecb11d5906290eba10af694fb9e3e7f9fc208a311dc33ca837eb0"
```

With it, a plan knows what every package is without downloading a source: a style reads the
project's own files, such as its `Cargo.lock`, only when the package is built, and the build
stops if the style makes something else from the same input. In a checkout of grapes, wrath
records a new source or a changed style the first time it builds, and says so. A plan only
reads locks, downloads nothing, and says when one is behind. `wrath dev lint` brings every
lock up to date. `--locked`, on any command, writes none and fails instead, which is what a CI
wants: `wrath dev lint --locked` fails on a lock someone forgot to update. With a pinned grapes,
as a machine has, a lock that's behind is an error: nothing is written into a version someone
pinned. That version of
grapes was committed without running `wrath dev lint`; a newer one, or a checkout given with
`--source grapes=DIR`, gets past it.

A style that reads a lock of the project's own, such as cargo's `Cargo.lock`, takes each crate's
hash from there, so the recipe's lock pins only the project itself. A style that reads a list
without hashes, such as Go's module list, gets every module pinned in the recipe's lock instead.

## Styles

A style writes the build script from the project's own files, so a recipe only says what's
different. There are nine:

| Style | For | Picked by |
|---|---|---|
| `autotools` | `./configure && make` | `configure` |
| `meson` | Meson projects | `meson.build` |
| `cmake` | CMake projects | `CMakeLists.txt` |
| `cargo` | Rust | `Cargo.lock` |
| `go` | Go | `go.sum` |
| `zig` | Zig | `build.zig.zon.json` |
| `python` | Python programs | `uv.lock` |
| `npm` | JavaScript programs | `package-lock.json`, `pnpm-lock.yaml` |
| `prebuilt` | a project's own build for other distributions, such as a browser | never: a recipe names it |

Every option of every style, with its type and default, is in grapes'
[styles reference](https://github.com/wrath-os/grapes/blob/main/docs/reference/styles.md), which
`wrath dev docs` writes from the styles themselves. Every style takes `env` and `install` (shell
run after installing, for what the project's install leaves out). The cargo, go, zig, python and
npm styles read the project's own lock, fetch each crate, module or package on its own and build
offline. You never write a vendor hash. `prebuilt` copies a build made elsewhere into the package
and points its programs at wrath's loader and libraries.

A style also fixes what it knows about its ecosystem once, for every recipe: the cargo style
tells `openssl-sys` to use the system's OpenSSL, and puts the vendored copy of a crate whose
build script writes its code in a different order each time into one order. When a recipe needs
a fix that any other project using the same crate or module would need too, it belongs in the
style.

Styles are Starlark, in grapes' `styles/`. A style is a `build(recipe, options)` function that
returns the script and the dependencies it adds, plus a `style(...)` declaration of its options.
`meson.star` is a good one to read: it's short, and it shows how a style can check a recipe
against the project before anything builds. A value a style puts in the script goes through
`shell.quoted(text)`, which keeps it one word and lets `$PREFIX` and the like still expand.

## What the script sees

A build runs in a sandbox with no network. Its script gets:

| Variable | Is |
|---|---|
| `$PREFIX` | where the package will live, `/wrath/store/<hash>-<name>` |
| `$DEST` | where to install to, so `make install DESTDIR=$DEST` |
| `$OUT` | the package's own directory as the build sees it |
| `$NPROC` | how many jobs to run |
| `$WRATH_DEP_<id>` | where a dependency is, such as `$WRATH_DEP_gettext` (`-` becomes `_`) |
| `$WRATH_LIB_<id>` | where a dependency's libraries are: its own directory, or the output they're split into |
| `$WRATH_SEED` | where the prebuilt compilers everything starts from are, for the toolchain's recipes |
| `$WRATH_ARCH`, `$WRATH_OS`, `$WRATH_TRIPLE` | the target, as in URLs above |
| `$WRATH_ARCH_NAME` | the target as the project names it, from `arch_names` |
| `$WRATH_LOADER` | the loader the package's programs run with, for a program built elsewhere |
| `$WRATH_LOADER_NAME` | the loader's file name on this target, `ld-linux-x86-64.so.2` |

The current directory is the unpacked source, a tarball or a zip, without the directory around
its files.

## The packaging loop

Add the recipe, then build just that package:

```sh
wrath build grim
```

On a terminal you get a line per package that keeps updating with its time and latest output.
`-v` shows everything instead. The full log is always in `build/work/logs/<id>.log` in the
wrath checkout building it.

When a build fails, the error usually comes with a hint. A missing pkg-config module, header or
program gets matched to the recipe that has it, and so does a fallback subproject Meson tried to
fetch or an install that wrote outside the prefix:

```text
error: `grim` Failed after 4 s, see build/work/logs/grim.log
  hint: `wayland` has the program `wayland-scanner`: add it to `deps`
```

Once it builds:

```sh
wrath build grim --check        # no build logs left in it, its smoke commands, its own tests
wrath dev lint                  # locks up to date, files where they go, no target written out
wrath dev lint --redundant grim # dependencies it lists that another one also brings
wrath dev repro grim            # build it again in a VM a year ahead and compare
wrath dev outdated              # every recipe against upstream's newest release
```

To use it on your machine before it's in grapes, point your configuration at your checkout of
grapes for the apply, and add it as any package:

```sh
wrath add grim
wrath apply --source grapes=~/src/grapes
```

When packaging goes wrong in a way the tool could have caught, it goes in grapes'
[packaging findings](https://github.com/wrath-os/grapes/blob/main/docs/packaging-findings.md):
what happened, what we did, what would prevent it. Most of the hints above started out there.

## Lean packages

A machine downloads a package and what it refers to, never what built it, unless it has to build
it itself. So whatever a package keeps a path to is something every machine with it downloads.
One stray path can be expensive: a test script whose `#!` line named the build's own bash used to
pull every prebuilt compiler into python3, 330 MiB for one line.

What to leave out:

- **Tests and examples the project installs.** Most projects have a switch for it, such as
  Python's `--disable-test-modules`. A project's tests belong in `check`, which runs them in the
  build tree.
- **Static libraries nothing links,** such as Python's `--without-static-libpython`. Those in
  `lib/` go to the development output anyway; one somewhere else stays with the program.
- **Build tools a program only mentions,** such as a compiler's path written into a
  configuration file for show. Remove the file, or the line, in `install`.

`wrath build PKG --check` says what a machine with the package downloads: how much, and the
biggest store paths in it. It fails a package that refers to the seed. `wrath dev lint
--redundant PKG` shows dependencies the recipe lists that another one already brings.

## Reproducible packages

The same recipe should build the same bytes anywhere. That's what lets a machine trust a cache:
anyone can rebuild a package and compare. It also saves downloads, since a package that comes out
the same keeps its store path, so nothing that depends on it changes either. The builder takes
care of the usual causes (see above). `wrath dev repro PKG` builds it a second time in a VM, a
year ahead, as another user on fewer cores, and keeps both copies of each file that differs in
`build/work/diffs/PKG/`.

When it differs, the cause is almost always something walked in an order that changes from one
run to the next:

- **Hash tables seeded at random,** in a build script or code generator: Rust's `HashMap`, Lua's
  tables, Go's maps. Old releases are the usual culprits; Fennel 1.0 wrote its output in Lua's
  table order and 1.6 doesn't. A crate or module that does it gets its fix in the style, so every
  recipe that uses it is fixed at once.
- **Directory listings,** whose order is the filesystem's. Sorting them fixes it.
- **Timestamps and build paths** a build writes despite `SOURCE_DATE_EPOCH`. A project's switch
  for reproducible builds, when it has one, usually covers them.

A file that differs in its first bytes, such as a `.pyc` file, says where to look. For a program,
`strings` on both copies and a `diff` of the output usually finds the part that moved.

## What's not there yet

- Python, Node, Ruby and the other language ecosystems don't have styles yet.
- `wrath info <id>` for a project's build options, so you don't have to read `meson.options` by
  hand.
