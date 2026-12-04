# 0053: A home of your own

Status: accepted, 2026-12-05. Builds on 0052 (packages for users through the agent) and 0051
(where a machine's configuration is); brings back what 0017 dropped.

## Context

A user's packages, files and services come from the system's configuration, `[users.NAME]`, so
changing them takes whoever can apply the system. 0017 dropped homes a user keeps and switches
themselves because only root writes the store. 0052 gives everyone the agent's `provide`, which
fetches or builds any package for them, and leaves the rest of a home to this decision.

Home Manager is what people use for this elsewhere, standalone or inside the system's
configuration. What they like: one file for their dotfiles, packages and user services, and
rollback. What they complain about: a second tool with its own commands and its own idea of
generations, slow evaluation of the whole package set, files it refuses to replace without a
backup flag, and never being sure which package set a name comes from. The system has one, the
home has one or borrows the system's, a shell command reaches for a third, and settings that
change a package in one place silently change it in another.

## Decision

### The same configuration, smaller

A home is a directory with `home.toml` and its lock. It takes the options `[users.NAME]` takes,
written at the top level, except those that belong to the account (uid, groups, shell,
password), which stay with the system:

```toml
packages = ["helix", "ripgrep", "acme#tool"]

[sources.acme]
url = "github:acme/recipes"

[files."~/.config/helix/config.toml"]
format = "toml"
settings = { theme = "onedark" }

[services.syncthing]
command = ["syncthing", "serve", "--no-browser"]
```

It's evaluated by the user's own wrath, as the user, as any configuration is. Its modules are
the user-scoped ones a system's `[users.NAME]` uses, so a home and a system say the same thing
the same way.

### Which configuration a command acts on

One configuration per command, found in this order, and the first line on stderr always names
it (`system /etc/wrath`, `home ~/dotfiles/home`, `project ~/src/app`):

1. `-C`, a directory or URL.
2. The project the command runs in.
3. Run by root: the system's (0051).
4. Run by anyone else: their home.

`--system` and `--home` pick 3 or 4 from anywhere, so `wrath plan --system` shows what the
system would do without sudo, and `sudo wrath ... --home` is refused (root has no home). A
system apply never touches a home, and a home apply never touches the system. They are two
configurations with two lines of generations, which only meet where described below.

Machines without a running wrath system have no 3: everyone gets their home.

### Where a home is

As for a system (0051). A home's configuration can say where it's kept:

```toml
from = "github:ada/dotfiles//home"     # newest main
from = "github:ada/dotfiles/4c1e2aa//home"   # that commit
from = "path:/home/ada/dotfiles/home"   # a checkout
```

Given no `-C`, a command uses the current home generation's `from`, and `~/.config/wrath` when
it names none or there's no home yet. The first apply from elsewhere is
`wrath apply -C github:ada/dotfiles//home`; after that a plain `wrath apply` finds it, because
the configuration said so. Nothing is remembered from how a home was first applied.

### One home on several machines

A home has roles as a system does (0008), and no conditions of its own: what differs between
machines is a role's file, and what's shared is included.

```text
dotfiles/home/
  common.toml               packages, editor, shell, git
  roles/framework.toml      include = ["common.toml"], plus niri, wezterm, syncthing
  roles/work-ubuntu.toml    include = ["common.toml"], plus what work needs
  secrets/
  wrath.lock                one lock for every role
```

A machine picks its role the way a system's does, by its name, or with `--role`, and
`wrath check` in the home checks every role. A home without `roles/` has `home.toml` and one
role, as `system.toml` is a system with one.

### A home, or `[users.NAME]`

Both stay. They take the same options, so moving lines between them is a cut and a paste.
`[users.NAME]` suits someone with one machine, or a person the machine's owner sets up. A home
suits someone who keeps their own things apart from the machine's, applies them without sudo,
or uses them on more than one machine. The docs say so where they introduce homes.

### Sources and versions

A bare name means the configuration's grapes; `acme#tool` means a source that configuration
declares; a set at another commit is a source like any other. Nothing else is inherited between
configurations: a source one declares, or a build one changes, never reaches another.

```toml
packages = ["jq", "old#helm"]

[sources.old]
url = "github:wrath-os/grapes/1d06008"
```

Which sources a configuration has, and at which version:

- A system's and a project's lock pins all of theirs. A project is shared between machines and
  people, so it always carries its own.
- A home has the sources it declares, and grapes, which every configuration has without
  declaring it. A source the system declares and the home doesn't is not the home's: a home
  that uses `acme#tool` says where acme is, so the same `home.toml` works on a machine with no
  wrath system, and a system dropping a source never breaks someone's home.
- On a wrath machine, a source the home and the system both have, by the same name and URL,
  is at the system's version. That's grapes for every home, and any other source declared in
  both. Most desktops have one person running both, who wants one version of everything:
  their home and their system move together, share every path, and `wrath update` happens
  once, for the system. `follow_system = false` on a source keeps it at the version the home's
  own lock pins:

  ```toml
  [sources.grapes]
  follow_system = false
  ```

- The home's lock pins every source the home has, and that pin is what's used wherever the
  system doesn't have the source, or there's no wrath system at all. On those machines,
  `wrath update` in the home moves it.

Every home generation records the grapes it was built from, so `wrath history` shows it and a
rollback goes back to those packages. A home doesn't change when the system does. After a
system upgrade, the home's next plan says what moving to the system's grapes changes
(`grapes 1d06008 -> 3a9f2c1, with the system`), `wrath status` says the home is behind, and the
next `wrath apply` in the home takes it.

The command line follows the same rule: `wrath shell jq` gives the jq of the configuration the
command would act on, so in a project it's the project's, elsewhere the user's home's (by
default the system's grapes again), and as root the system's.

Where configurations meet:

- `PATH` puts the project first, then the home, then the system. A program in more than one is
  fine, and `wrath plan` in a home says when one of its packages hides the system's
  (`jq 1.8.1 hides the system's jq 1.7`).
- Within one configuration, two packages with the same program is an error, as today.
- A home's own grapes may need a newer wrath than the machine runs. The agent's wrath checks the
  set's host API and refuses with what to update, which is the machine's wrath.

### Built through the agent, switched by the user

A home's generation is a store path: the files it writes, its user units, and links to its
packages' programs. Packages come from `provide` (0052). The rest is what the system's build
makes for `[users.NAME]`, worked out by the user's wrath with the same code, and the agent
stores it as a tree: each path a file, by the hash of its text, or a link into the store.

```json
{"verb": "store", "kind": "home", "keep": "/home/ada/.local/state/wrath/home/generations/4",
 "entries": {"files/.config/app.toml": {"kind": "file", "mode": 420, "object": "3f2a…"},
             "bin/hx": {"kind": "link", "target": "/wrath/store/…-helix-25.07/bin/hx"}},
 "objects": {"3f2a…": "theme = \"onedark\"\n"}}
```

The path's name is the hash of what's in it, so what a user stores can only ever be found under
the name of exactly that content, and nobody else's path changes. The agent checks every path
stays inside the tree, files have ordinary modes and the text their hash says, links go into
the store, and the whole is under a limit. Nothing in it is built or run as root. It's kept for
the user while `keep` points at it.

The user's wrath then switches as the user: it links the generation's files into the home the
way activation links a system's (removing what the previous generation linked and it doesn't,
leaving the user's own files alone and saying so), reloads their service manager and starts or
restarts the units that changed. `~/.local/state/wrath/home/generations/N` links each generation,
and `current` the one in use. Each link is a kept link for `clean` (0052).

### Same verbs

In a home, `wrath plan`, `apply`, `history`, `rollback`, `update` and `clean` act on it. The
plan says what each change does, on the tiers a system's plan uses: a file is `live`, a user
unit `restart`, a package `live`. `try` stays with systems for now: a bad home is undone with
`rollback` from any shell, which a bad system can't always offer.

### Secrets

As a system's, with the home's own key where the system has the machine's. `wrath secret edit`
in a home encrypts to the home's `secret_recipients`, and the files live in `secrets/` beside
`home.toml`, so they go in git with it:

```toml
secret_recipients = ["age1…"]   # this home's key on each machine, and yours

[secrets.github-token]

[files."~/.config/gh/hosts.yml"]
text = "github.com:\n  oauth_token: ${secret.github-token}\n"
```

- Each home gets a key of its own on each machine, made by the first apply at
  `~/.local/state/wrath/home/key` (mode 0600), and `wrath secret recipients` prints it to add,
  as a machine's host key is added for a system. Secrets are decrypted with it and nothing else,
  so nothing waits for a passphrase at login.
- The encrypted files go into the home generation as they are. They're decrypted only on the
  machine, by the user's wrath, into `$XDG_RUNTIME_DIR/wrath/secrets` (memory, the user's only),
  at apply and by a user unit at login. A file that uses a secret is filled in there, and the
  home links to it, so the plain text never reaches the store.
- Root and the agent never decrypt a home's secrets.

### A home and the system

A user can have both. The system's `[users.NAME]` links first. A home that writes a file the
system writes is an error in the home's plan naming both. When a system starts writing a file a
home already does, the system's plan says so, the system's link wins, and the home's next plan
fails until one of them lets go. Root has no home: root's files are the system's.

### On other Linux

A home asks nothing of the machine but a store at `/wrath/store`, and packages carry their own
libraries, so the same cache serves any Linux. `sudo wrath setup`:

- installs wrath at `/wrath/bin/wrath`, makes `/wrath`, and installs the agent as a systemd
  socket and service, as on a wrath machine;
- writes `/etc/wrath/agent.toml`: the caches it trusts and their keys, and who may `provide`
  (the user who ran sudo, and anyone named with `--allow`);
- puts the home's `bin` on `PATH` with one line in the shell profile and a file in
  `environment.d`.

Running it again upgrades wrath, and `wrath setup --remove` undoes all of it but the store.
`--single-user` makes the store the user's and installs no agent; 0052's fallback already writes
a store the user can. On Ubuntu 24.04 and later, AppArmor keeps unprivileged user namespaces
from the build sandbox, so a single-user store there only fetches, unless setup installs a
profile for wrath. With the agent, builds run as on a wrath machine.

macOS waits until grapes has packages for it.

## In the core, and outside it

Core, about 500 lines with tests: the `store` verb and its checks; finding a home, its
`from` and `--home`/`--system`; generation links under the user's state; switching a home with
what homes.rs already does for systems, run as the user; plan tiers for user units and hidden
packages. `wrath setup` and the agent reading `agent.toml` where there's no running system is
about 300 more.

grapes: a home's module set, which is the user-scoped modules, and refusing the account options
at the top level.

## Consequences

- A user changes their own packages, files and services without sudo, with a plan and rollback,
  and shares the store with everyone else on the machine.
- Where a package comes from depends only on the configuration a command acts on, which every
  command names first.
- The machine's configuration stays the place for what's the machine's.
- wrath runs on other Linux for a home and for projects, with the same cache.
- A user can fill the store with stored content up to the limit; `clean` drops a home's old
  generations like a system's, after `--keep`.

## Rejected

- Root evaluating the user's home: it would read the user's files as root, and evaluation is the
  user's to do.
- A separate home tool with its own commands: the same verbs act on whatever configuration the
  command is in.
- Writing a home's files straight into `~` without a store path: no generations, so no rollback.
- A home that always pins its own grapes: on a desktop with one person, it means two updates
  for one wish and two copies of everything whenever they drift.
- A home that switches when the system does: a system apply would change someone's home behind
  their back, and a broken home would hold back a system.
- Applying system and home together: they have different owners, and a failed home must never
  hold back a system.

## Open

- Upgrading a home on its own, later: the system's `updates` options in the home, run by a user
  timer, applying when the system's grapes or the home's `from` moves.
- `try` for a home, if it turns out to be wanted.
- macOS, once grapes builds for it.
