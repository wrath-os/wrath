# 0051: Where a machine's configuration is

Status: accepted, 2026-12-04. Amends 0040.

## Context

Install copies the configuration it was given to `/etc/wrath`, always. A machine whose
configuration says `updates.from` never reads that copy again: commands given no `-C` use the
running system's `from` (0040). The copy stays, looks like the configuration, and goes stale. On
the Framework it was two weeks behind the commit it ran, next to files the generation writes
there itself (`model.json`, `packages.json`, `model-hash`).

The copy is also a trap. If a commit drops `updates.from`, the next plain `wrath apply` reads
`/etc/wrath` again and applies the configuration from install day.

NixOS reads one fixed place, `/etc/nixos`, and remembers nothing about where a machine was
installed from. Following a repository is declared (`system.autoUpgrade.flake`), and only the
upgrade timer uses it. wrath keeps 0040's choice that a declared `from` counts for commands typed
by hand too: `sudo wrath apply` does what the timer would, and it's written down in the
configuration, so nothing about it is remembered from install.

## Decision

- Where a machine's configuration is comes only from what its configuration declares. Nothing is
  recorded from how it was installed. Given no `-C` and outside a project, a command uses the
  running system's `updates.from`, and `/etc/wrath` when it names none.
- `from` takes what `-C` takes, a local checkout included (`path:/home/you/machines/framework`).
  A machine installed from a clone either follows the repository or applies from the checkout,
  whichever its configuration says.
- Install copies the configuration to `/etc/wrath` only when it names no `from`. When it names
  one, `/etc/wrath` holds only what the system writes there.
- `/etc/wrath` counts as a configuration when it has `system.toml` or `roles/`. A machine with
  neither and no `from` says so, and when its running generation came from somewhere, names it,
  rather than reading a directory of generated files.
- On a machine that follows `from`, a configuration left in `/etc/wrath` from an earlier install
  is pointed out by `plan` and `apply`, since nothing reads it.
- A plan that applies a configuration without `from` on a machine that follows one says that
  plain commands read `/etc/wrath` from then on.
- Each generation still records where its configuration came from, for `status` and `history`.

## Consequences

- `/etc/wrath` means one thing: the configuration you edit on the machine. A machine that follows
  a repository has none there to mistake for it.
- Moving a machine from following to a local configuration is a step someone takes: put one in
  `/etc/wrath`, or give `from` a checkout.
- Machines installed before this keep their copy until someone deletes it; `plan` says it's
  unused.
- The generated files stay in `/etc/wrath` for now. Moving them out would leave the directory to
  the configuration alone, and is left for later.
