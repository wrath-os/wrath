# A home of your own

Your programs, dotfiles and services can live in a configuration of your own, which you apply
yourself, without sudo. It's the same language as the system's: `home.toml` holds what
`[users.you]` would in the system's configuration, at the top level.

```toml
# ~/.config/wrath/home.toml
packages = ["ripgrep", "helix", "jq"]

[environment]
EDITOR = "hx"

# Who you are to git and Jujutsu, unless their own settings say otherwise.
[identity]
name = "Ada Lovelace"
email = "ada@example.org"

# In repositories under ~/work, another email; the name stays.
[identity.repositories."~/work"]
email = "ada@analytical.example"

[programs.git]
enable = true

[files."~/.config/helix/config.toml"]
format = "toml"
settings = { theme = "onedark", editor = { line-number = "relative" } }

[services.syncthing]
command = ["syncthing", "serve", "--no-browser"]
```

```console
$ wrath plan
home /home/ada/.config/wrath
packages
  + helix (tier: live)
  + jq (tier: live)
  + ripgrep (tier: live)
files
  + ~/.config/environment.d/60-wrath.conf (tier: live)
  + ~/.config/git/config (tier: live)
  + ~/.config/helix/config.toml (tier: live)
  + ~/.config/wrath/session.sh (tier: live)
services
  + syncthing.service (tier: restart)
$ wrath apply
...
home generation 1 is current
```

The first line says which configuration a command acts on, so it's always clear whether it's
your home or the system.

## Which configuration a command acts on

With nothing given, wrath picks, in this order:

1. the directory given with `-C`
2. the project you're in
3. the system, when root runs it
4. your home, for anyone else who has `~/.config/wrath/home.toml`

`--home` and `--system` pick one from anywhere: `wrath plan --system` shows what the system would
do, without sudo. Root has no home, so `sudo wrath --home` is refused. Someone without a home
of their own acts on the system as before.

## The verbs

A home has the same verbs as the system:

- `wrath plan` and `wrath apply` show and switch to what the configuration says
- `wrath add ripgrep` and `wrath remove jq` change the home's `packages` and lock them
- `wrath status` says which home generation is current
- `wrath history` lists the generations, and `wrath rollback` goes back to the one before, or to
  `wrath rollback N`

`try` and `--boot` are for the system; a home switches with `apply`.

`wrath apply --watch` follows your edits: a save that only changes files applies at once, and
programs that read them again on a reload or a signal are told. Anything more, a package, a
service, a secret, shows the plan and asks first. Ctrl-C asks whether to keep what runs; if not,
the home goes back to the generation it had when watching began. Either way, only the
generation you keep stays in `wrath history`.

## Where things go

Each apply makes a generation, linked under `~/.local/state/wrath/home/generations`, with
`current` pointing at the one in use. Its programs are in `current/bin`, which comes first on
`PATH` from your next login, before what the system gives you. Files are linked into your home
through `current`, so a rollback changes them all at once.

A file of your own that was there before is left alone, and `apply` says so. To have wrath take
it over, move yours aside and apply again.

Services start in your user's service manager when you apply, and restart when they change.
Over ssh without a session they start at your next login.

## Secrets

Secrets work as a system's do, with your home's own key where a system has the machine's. Each
home has a key on each machine, made the first time you ask for it, and
`wrath secret recipients` prints it:

```console
$ wrath secret recipients
age1s8zrhzxdzflh94xw2chw79nq9mj0qe5a9t9acngy9ajmwwdxc4mqkmd0wy
```

Add it, and your own key, to `secret_recipients`, then `wrath secret edit` encrypts each secret
into `secrets/` beside `home.toml`, so it goes in git with the rest:

```toml
secret_recipients = ["age1s8zrhz...", "ssh-ed25519 AAAA... ada@laptop"]

[secrets.github-token]

[files."~/.config/gh/hosts.yml"]
text = "github.com:\n  oauth_token: ${secret.github-token}\n"
```

The encrypted files go into the home generation as they are. Your wrath decrypts them with the
home's key into `$XDG_RUNTIME_DIR/wrath`, which is in memory and yours alone, when you apply and
at each login, and fills in the files that use them there. `~/.config/gh/hosts.yml` links to
the filled-in copy, so the plain text never reaches the store. A secret's `path` links it into
your home as it is, such as `path = "~/.netrc"`. Nothing waits for a passphrase at login, and
nobody else on the machine, root and the agent included, decrypts them.

On a new machine, add that machine's home key to `secret_recipients` and run
`wrath secret rekey` where you have a key that already decrypts them.

## On a wrath machine

Your home uses the system's grapes, so your packages and the system's are the same versions
and share the store. `wrath update` happens once, for the system. A home doesn't change when
the system does: after a system upgrade, `wrath status` says your home is behind and its next
plan shows the move:

```console
$ wrath plan
home /home/ada/.config/wrath
sources
  grapes 1d06008 -> 3a9f2c1, with the system
```

A source your home declares that the system has too, at the same URL, is at the system's
version the same way. One the system has and your home doesn't isn't your home's: say where it
is, so the same `home.toml` works on a machine without wrath. To keep a source at the version
your home's own lock pins instead:

```toml
[sources.grapes]
follow_system = false
```

Your lock keeps its own pins either way, and those are what's used where the system lacks a
source.

Packages come from the machine's store. When you can't write it, wrath asks the machine's agent
to build or fetch them and to keep your home's generation, so nobody needs sudo. The system
configuration lets people do this with the agent's `provide.people`.

Configuring someone under `[users.NAME]` in the system's configuration still works, and
`wrath add --user NAME jq` adds to their packages there. Both can be used at once: the system's
files for a user and their own home's are linked side by side. A file both write is an error
in the home's plan, which names it, until one of them lets go.

## On other Linux

A home needs nothing from the machine but a store at `/wrath/store`, and packages carry their
own libraries, so the same `home.toml` works on a Linux machine without a wrath system.
The install script fetches wrath into the store, checking each piece against the sum it
expects, and sets the machine up for it with `wrath setup`:

```console
$ curl -fsSL https://cache.wrath.build/install.sh | sh
fetching …-wrath
wrath at /wrath/bin/wrath
the agent, for ada
your home's programs on PATH from your next login
packages named alone from github:wrath-os/grapes at 3f9c2e1
```

Arguments after `sh -s --` go to setup, such as `--allow ada` or `--single-user`. To use a
cache of your own, run setup with a wrath that's in the store:
`sudo /wrath/bin/wrath setup --cache https://cache.example.org --cache-key example-1:…`.

Setup installs wrath at `/wrath/bin/wrath`, starts the agent on the socket people reach, lets
whoever ran sudo, and anyone named with `--allow`, get packages and keep a home through it, and
puts `/wrath/bin` and your home's `bin` on `PATH` for login shells and your session. The agent
fetches from the caches named with `--cache`, trusting what the `--cache-key` keys signed, and
builds what they don't have.

There's no system grapes there to follow, so your home uses the grapes its own lock pins, and
`wrath update` in your home moves it. Outside a home or project, `wrath run jq` and `wrath shell`
take packages named alone from the grapes setup pinned: the one the cache was built from, so
they're fetched rather than built. Running the install script again moves it along with wrath,
and `sudo wrath setup --grapes github:you/grapes` pins another set, at its newest commit or at
`URL/COMMIT`.

A service finds programs by name only in your home's packages. To run one of the machine's own,
such as its shell, give its path: `command = ["/bin/sh", "-c", "..."]`.

Running setup again upgrades wrath to the one running it. `sudo wrath setup --remove` undoes it
all but the store. `--single-user` gives the store to whoever ran sudo and runs no agent; their
own wrath writes it directly.
