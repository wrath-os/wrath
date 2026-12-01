# 0049: Node and Python

Status: proposed, 2026-12-01.

## Context

Two different needs come with JavaScript and Python:

- A project in either language wants its toolchain (node with pnpm or bun, python with uv) and
  then installs its own dependencies, the way it does on any distribution. That's most of
  daily use.
- Programs written in either language want to be packages: language servers, formatters, CLIs,
  and services. Those need their dependencies built and pinned like any package.

0025 already says how the second works in outline: an npm style found from `package-lock.json`
or `pnpm-lock.yaml`, a python style from `uv.lock`, each reading hashes from the lock and never
resolving versions. 0015 and the `foreign` module run programs built for other distributions
through a loader at `/lib64`. This decision fills in what those leave open.

What others got wrong: Nix packages a project's dependencies even for development, so every
`npm install` is a fight and node2nix, dream2nix and poetry2nix each came and went; nix-ld
appeared because downloaded binaries didn't run. Distributions that ship one node and one python
leave projects stuck on the wrong version.

## Decision

### Toolchains are packages, in several versions

- `node`, from nodejs.org's builds through the prebuilt style first, then from source. One
  package per maintained major line (`node@22`, `node@24`), as `jq@1.7` works today (0017).
- `pnpm` as its standalone build, and `bun` through the prebuilt style. corepack is gone from
  node 25, so pnpm can't rely on it.
- `python3` from source as now, with more than one minor line, and `uv`, which exists.

### A project installs its own dependencies

A project's configuration names the toolchain, and the project's own tools do the rest:
`pnpm install`, `uv sync`, with `node_modules` and `.venv` in the project as usual. wrath doesn't
package a project's dependencies for development, and nothing generated is committed.

What makes that work on a store system:

- The `foreign` module is on in a project's shell, so binaries that packages download (esbuild,
  swc, biome, prisma's engines, a downloaded `ruff`) find a loader and libraries.
- Python's manylinux wheels load into our python and expect `libstdc++.so.6`, `libgcc_s.so.1`
  and `libz.so.1` beside glibc. The project's shell puts those on the foreign library path.
- Native modules that compile on install (node-gyp, a Python sdist) find a compiler, headers and
  pkg-config in the project's shell, as for any C project.

### Programs from npm and Python are packages through styles

The npm style reads `package-lock.json` (version 2 or 3) or `pnpm-lock.yaml`:

- Each entry's tarball is a source, checked against the lock's `integrity`. npm's integrity is
  SHA-512 in SRI form (`sha512-<base64>`), so the fetcher learns that hash beside SHA-256. That's
  the one change to the core, and small.
- The build fills npm's cache from those files with `npm cache add` and runs `npm ci --offline`
  (or `pnpm install --offline --frozen-lockfile` with its store), then copies the package and
  its `node_modules` into the prefix with a launcher in `bin`.
- Install scripts run inside the sandbox, with no network, like any build step. One that
  downloads something fails there, which is what a hermetic build wants; the recipe then gives
  that download as a source.
- Git dependencies (0028) are fetched by commit.

The python style reads `uv.lock`, and later `pylock.toml` (PEP 751) when projects use it:

- Each wheel and sdist is a source with the lock's SHA-256, which the fetcher already takes.
- The style picks, per dependency, a pure wheel, else a wheel for the target (manylinux, the
  architecture, the python's ABI), else the sdist built in the sandbox.
- The build runs `uv pip install --offline --no-index --find-links <dir>` into the prefix and
  writes launchers that start the package's python.

Both styles are Starlark (0025): the locks are decoded in Rust (`decode.json`, `decode.toml`, and
`decode.yaml`, added for pnpm), and the style says what an entry means.

## Order

1. `node` and `pnpm` and `bun`, prebuilt; a project scenario: `pnpm install` and `uv sync` in a
   project with an esbuild dependency and a manylinux wheel, then running both.
2. SHA-512 integrity in the fetcher.
3. The npm style, with one program: typescript-language-server or prettier.
4. The python style, with one program from a `uv.lock`.
5. `node` from source, once the rest works.

## Rejected

- Packaging a project's dependencies for development. It's what makes Nix painful for node and
  python, and the project's lock already pins them.
- Generating a lock of our own from the project's (node2nix, poetry2nix). Styles read the
  project's lock as it is (0025).
- Resolving versions in a style. A program without a lock gets one upstream or a lock in the
  recipe's directory, and the style never resolves.

## Open

- Which packages need a source beside their lock: an install script that downloads a binary,
  such as a browser for a test runner.
- Whether bun's own lock (`bun.lock`) gets a style, once something people want ships with only
  that.

## Built so far

- `node` 26, `pnpm` 12 and `bun` (2026-12-01). node 22 and 24 wait for building from source:
  patchelf breaks their large-page segment.
- SHA-512 integrity in the fetcher: a source's `integrity` is checked on its first fetch, and
  its lock pins SHA-256 as for any source.
- Styles see the target (`recipe.arch`, `recipe.os`), for packages that only install on some.
- The npm style for `package-lock.json` 2 and 3: each package unpacked at the path the lock
  installs it at, `npm rebuild` offline, the scripts npm runs before publishing, then dev
  packages removed. dockerfile-language-server builds with it and answers a client.
- The python style for `uv.lock`: wheels picked by tag for the target, else the sdist; the
  project and any sdists built with `python-build-backends` (setuptools, hatchling, flit,
  poetry-core, pdm-backend), a package pinned by a lock of its own. yt-dlp builds with it,
  loading its native wheels. posting waits for python3 with sqlite3.
- `pnpm-lock.yaml` 9 in the npm style: the lock's tarballs are served to pnpm on loopback inside
  the build, at the registry's paths, and `pnpm install --frozen-lockfile` installs from them.
  Only what package.json's `files` lists is installed. typescript-language-server builds with
  it; it uses the project's own TypeScript, so a `typescript` package comes later.
