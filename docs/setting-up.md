# Setting up a machine

Once wrath runs a machine (see [Installing](installing.md)), everything about
it lives in `/etc/wrath`, unless its configuration says it upgrades from a repository (see
[below](#upgrading-from-a-repository)). This page is about what goes in there and the day-to-day
loop of changing it. [Desktops and servers](desktops-and-servers.md) goes through the parts most
machines need, such as the network, a desktop and backups.

## The loop

It's the same three steps every time:

```sh
$EDITOR /etc/wrath/system.toml
wrath plan      # what would change, and when it takes effect
wrath apply     # shows the plan again, asks, then switches
```

`apply` builds what's new, makes a new generation and switches to it. It also writes anything
new into `wrath.lock`. Keep `/etc/wrath` in git (or jj) and you have the history of every
change you meant to make, next to `wrath history`, which has every system you actually ran.

When you're tuning something, such as a theme or your niri binds, let wrath follow along:

```sh
wrath apply --watch
```

Each save is tried at once when it only changes programs' own settings, files a bad edit can't
lock you out with. Anything more, a package, a service, sudoers, shows the plan and asks first.
Nothing becomes a generation while you watch: Ctrl-C asks whether to keep what runs, and
otherwise switches back. If the watcher dies, what it tried switches back on its own within ten
minutes, or at the next reboot. `--host NAME` watches for another machine, where sudo asks for
your password once, when watching starts.

## One file or several

`system.toml` is where a configuration starts. For a small machine it can hold everything. When
it grows, split it up. Two directories are read without being named:

```text
/etc/wrath/
├── system.toml
├── desktop.toml       # read because system.toml includes it
├── services/web.toml  # every *.toml under services/ is read
└── users/john.toml    # configures users.john
```

Every `*.toml` under `services/` sets options from the top, like `system.toml` does. Each
`users/NAME.toml` configures the user `NAME`, so it has no `[users.NAME]` header: write
`extra_groups = ["wheel"]` where `system.toml` would say `[users.john]` first. Don't include
these files: they're read anyway, and `check` says so if you do.

Any other file is read when something includes it, by its path from the configuration's root.
There are no wildcards:

```toml
# /etc/wrath/system.toml
include = ["desktop.toml"]

[system]
hostname = "framework"
```

Included files set options exactly like the main file does, and nothing is merged behind your
back. If `desktop.toml` and `system.toml` both set `services.ssh.port` to different things,
that's an error pointing at both lines. When you want a value that something else may override,
say so:

```toml
[services.ssh]
port = { default = 2222 }
```

And when one file has to win over what others set, force it and say why:

```toml
[services.ssh]
port = { value = 22, force = "the office firewall only lets 22 through" }
```

`wrath why services.ssh.port` tells you which file set it, what it overrode, and the reason for
a forced value. Two files forcing different values is still an error.

## Users

A user's settings go in `system.toml` under `[users.NAME]`, or in a file of their own,
`users/NAME.toml`, without that header:

```toml
# /etc/wrath/users/john.toml
description = "John"
extra_groups = ["wheel", "video"]
authorized_keys = ["ssh-ed25519 AAAA... john@laptop"]
# what `openssl passwd -6` prints
initial_hashed_password = '$6$Hn0S2lSw$sQ0rK1pV8Z3xAqf7'
shell = "zsh"
packages = ["helix", "lazygit"]

[programs.zsh]
options = ["share_history"]
aliases = { ll = "ls -l" }
```

`wheel` can use sudo. The password hash only applies when the account is first created; change
your password with `passwd` on the machine and it stays changed. Each user gets a uid the first
time wrath sees them, recorded in the lock, so adding someone later never renumbers anyone
else. Set `uid` yourself if you need a particular one.

`shell` is `bash` (the default), `zsh`, `fish` or `nushell`; the system gets the shell and lists
it in `/etc/shells`. `programs.zsh` and `programs.nushell` write the user's own settings for
zsh and Nushell: aliases, lines to run at start, and for Nushell `settings` from its
`$env.config`, such as `show_banner = false`. A user's `environment` reaches whichever shell they
use, fish and Nushell included, since it's only names and values, written for each.

A user's `packages` end up on their own `PATH` only.

## Services

Most things you'd want running have a module, and enabling one is usually all there is to it:

```toml
[services.ssh]
enable = true

[services.tailscale]
enable = true

[audio]
enable = true

[desktop]
session = "niri"
```

`wrath options` lists everything there is, with types, defaults and docs, and
`wrath options services.ssh` narrows it down. For something no module covers, write the
systemd unit yourself, with systemd's own sections:

```toml
packages = ["rsync"]

[units."backup.service"]
Service = { Type = "oneshot", ExecStart = "/run/system/bin/rsync -a /home/ /var/backup/home/" }

[units."backup.timer"]
Timer.OnCalendar = "daily"
```

A unit starts with the machine when its `Install` section says so, as systemd's do. A timer
without one gets `Install.WantedBy = "timers.target"`, so the timer above runs the backup every
day. A service of your own that should run all the time needs
`Install.WantedBy = "multi-user.target"`.

## Programs' settings

A program's settings go in its own format into the file it reads, for a user under `~/.config`:

```toml
[users.john.programs.alacritty.settings]
font.size = 12

[users.john.programs.noctalia.settings.bar.main]
position = "top"

[users.john.programs.niri.settings]
prefer-no-csd = true
layout.gaps = 12
binds."Mod+Return".spawn = "alacritty"
'output "eDP-1"'.scale = 2.0

[users.john.programs.helix.settings.editor]
line-number = "relative"

[users.john.programs.gh.settings]
git_protocol = "ssh"
```

Programs that take settings this way: alacritty, bat, chromium, direnv, fuzzel, gh, helix
(`settings` and `languages`), niri, noctalia and zellij, and the browsers' preferences below.
Whatever you write goes into the file as it is, so a setting a newer version adds works without
waiting for wrath. bat's settings are its arguments: `theme = "ansi"` is `--theme=ansi`. gh keeps
its login in a file of its own, so `gh auth login` still signs in.

A config that's easier kept as a file of its own, such as a Lua one, goes in the configuration's
directory and is named with `source`, from the configuration's root:

```toml
[users.john.files."~/.config/wezterm/wezterm.lua"]
source = "wezterm/wezterm.lua"
```

niri's settings are written as KDL over niri's own defaults, so you only write what you change. A
table is a section and `true` is a flag. What niri writes on a node, such as a window rule's
`match = { app-id = "firefox$" }` or a bind's `allow-when-locked = true`, is written as a table
too, and a key can carry arguments, as `output "eDP-1"` does. niri applies a saved change by
itself, so an apply that only changes its settings shows up within a second.
`[programs.niri.settings]`, without a user, is for everyone, and a user's own go over it. A file
of your own where wrath would put one is left alone, and the apply says so.

### Browsers

Firefox and Zen take preferences, as `about:config` names them, for everyone or for a user, and
enterprise policies for everyone. Preferences are applied each time the browser starts, so a
change you make in the browser lasts until it restarts:

```toml
[programs.firefox.policies]
DisableTelemetry = true
DisablePocket = true

[users.john.programs.zen.settings]
browser.startup.homepage = "https://example.org"
"zen.view.compact" = true
```

They go in a profile called `default`, in `~/.config/mozilla/firefox` and `~/.config/zen`. A
`~/.mozilla/firefox` or `~/.zen` from before takes precedence, and the browser then doesn't read
wrath's: move it aside, or copy what you want to keep into the new profile.

Chromium keeps no settings file of its own a user could own, so it takes policies only, for
everyone: `policies` it enforces, and `recommended` it starts from and lets each user change.

```toml
[programs.chromium.policies]
BrowserSignin = 0
ExtensionInstallForcelist = ["cjpalhdlnbpafiamejdnhcphjbkeiagm"]

[programs.chromium.recommended]
HomepageLocation = "https://example.org"
```

### Look and keys

On a desktop, each user picks dark or light, icons and a cursor. GTK programs, browsers and the
cursor niri shows all follow it. A change applies at the next login.

```toml
[users.john.appearance]
dark = true
cursor_size = 32
```

keyd remaps keys for every keyboard, below every program and on the console too. Caps Lock as
Escape when tapped and Control when held:

```toml
[services.keyd.keyboards.default.settings.main]
capslock = "overload(control, esc)"
```

### Printers, smart cards and firmware

```toml
# Names such as printer.local, and printers and machines found on the network.
[services.avahi]
enable = true

# Printing to driverless printers, which speak IPP Everywhere, over the network or USB.
[services.printing]
enable = true

# Smart cards and security keys, such as a YubiKey for GnuPG.
[services.pcscd]
enable = true

# Firmware updates from the LVFS: `fwupdmgr refresh`, then `fwupdmgr update`.
[services.fwupd]
enable = true
```

Printing turns on avahi by itself. Add a printer with
`sudo lpadmin -p office -E -v ipp://printer.local/ipp/print -m everywhere`, or from the web page
at `http://localhost:631`. Print dialogs list the printers nearby without adding them.

A printer that takes PDF gets the job as it is. One that only takes raster images, PWG or Apple
raster, as many cheaper ones do, gets each page drawn for it first, by the print filters that
come with printing. Either way there's no driver to install. Printers too old to speak IPP
Everywhere, which need a driver of their own, don't print yet.

## The firewall

A firewall is on by default. It drops what comes in unless it's a reply, a ping, the bits IPv6
needs to work, or a port you opened. Modules open what their services need (the ssh module opens
its port), and you open the rest:

```toml
[networking.firewall]
allowed_tcp_ports = [8080]
trusted_interfaces = ["tailscale0"]
```

It lives in its own nftables table, `inet wrath`, so tables other programs make (tailscale has
its own) are left alone. A change replaces the table in one step, with no moment in between
where nothing is filtered.

## Trying something risky

Changing the network or SSH on a machine you're not sitting at is how you lock yourself out.
`try` switches for a while and then back on its own:

```sh
wrath try --for 5m
# still reachable? keep it
wrath keep
```

If you can't get back in, just wait. After five minutes the machine switches back to what it was
running. A reboot does the same, since the tried system was never made the default.

Some changes only show at a boot: a new kernel, the initrd, network settings read early. `try
--boot` has the next boot start the new generation once, without making it the default:

```sh
wrath try --boot
systemctl reboot
# came back up on it? keep it
wrath keep
```

If it doesn't come up, or fails its boot checks, the boot after starts what was running before.
`wrath status` says which of those happened.

## Going back

```sh
wrath history       # every generation, with what changed in each
wrath history 12    # the full plan for generation 12
wrath rollback      # back to the one before
wrath rollback 9    # back to generation 9
```

If a switch fails partway, say a service won't start, the new generation is still current and
boots next. wrath says so, and `wrath rollback` takes you back. Or fix what failed and run
`wrath apply` again: until the switch goes through or the machine restarts, `wrath status` says
it's unfinished, and the next apply plans from where it started, so it does all of it again.
When a rollback itself fails partway, `wrath rollback N` with the generation it names tries that
one again.

Every generation also has an entry in the boot menu, so if a change breaks booting you can pick
the previous one there. A generation that fails to boot three times stops being the default on
its own: the machine boots the last one that worked, makes it current again, and says so in
`wrath status` and as people log in. Applying the failed configuration again gives it fresh tries.
`boot.tries` sets how many it gets; a router might want `tries = 1`, so one bad boot is enough.

`wrath clean` removes old generations and what only they used. It keeps the current one, the
one running and the one that booted (after a boot fell back, those differ), plus the three before
the current one by default, and asks first. Anything copied into the store in the last hour stays
too, in case a switch is about to use it. Packages people got with `wrath shell` or `wrath run`
stay while a running program uses them or a project links to them, and for two weeks after
they were last asked for (`--unused-for` sets how long). Disk images `wrath build --image` made
go with their systems, except the copy `-o` put where you asked.
On a machine building from a wrath checkout, `wrath clean` removes from its store what no
build used in the last two weeks instead; `--unused-for` sets how long.

## What a good boot takes

By default a boot counts as good once the system is up. A machine nobody sits in front of can ask
for more, so a generation that boots but can't do its job goes back on its own too:

```toml
[boot.health]
checks = ["unbound.service"]          # units that must be running, or have finished fine
ping = ["192.0.2.1"]
gateway = true                        # the default route's gateway, set here or by DHCP
resolve = ["example.com"]
tcp = ["192.0.2.1:53"]                # host:port that must accept a connection
http = ["http://localhost:8080/health"]
within = "10min"                      # how long it has; the default is 15 minutes
```

A boot that fails a check, or doesn't pass them in time, reboots and uses up one of its tries.
`no_failed_units = true` fails the boot on any failed unit, which is strict, so it's off unless
you ask. A kernel panic reboots after 10 seconds (`boot.reboot_after_panic`), and
`boot.watchdog = "30s"` has the hardware watchdog reset a machine that hangs.

`gateway = true` is a good one for a machine you reach over the network: a change that takes its
address or route goes back by itself at the next boot. `wrath plan` also says when a change takes
an interface's configuration, an address or DHCP, so you can use `wrath try` instead.

Some services can be a check by themselves, such as `services.ssh.boot_health = true`, which
makes a boot good only once SSH runs. `services.tailscale` and each `services.nginx` instance
take it too.

To be told when a generation didn't boot, an automatic upgrade failed, or a disk of a ZFS pool
failed or went missing (`boot_failed`, `upgrade_failed` and `disk_failed`):

```toml
[notify.to.ops]
kind = "webhook"
url = "https://hooks.example.com/wrath"   # gets the event as JSON

[notify.to.pager]
kind = "command"
command = ["/usr/local/bin/page"]          # gets the event as JSON on stdin
events = ["boot_failed"]
```

Each place hears the events in its `events`, or else every event. The JSON says what happened,
on which machine, when, and what `wrath status --json` says.

## Starting clean at every boot

With `state.path` set, `/` is memory and is erased at every boot. Only what `[state]` lists is
kept, under that path, which has to be a mount of its own (a btrfs subvolume, say):

```toml
[state]
path = "/persist"
directories = ["/var/lib/tailscale", "/var/backup"]
files = ["/etc/machine-id"]
```

A user's file lists what to keep in their home the same way, with paths inside it:

```toml
# users/john.toml
[state]
directories = [".ssh", "src"]
```

`/etc/wrath` and wrath's own records are always kept, and so are users' passwords. The key
secrets are decrypted with has to be listed when there are secrets, and `check` says so when
it isn't. A machine then has only what its configuration lists, so nothing piles up unnoticed.

## Several machines from one configuration

Machines of the same kind can share a configuration through roles. Instead of `system.toml`,
the configuration has a file per kind:

```text
config/
├── common.toml
├── machines.toml
└── roles/
    ├── laptop.toml
    └── worker.toml
```

```toml
# roles/worker.toml
include = ["common.toml"]

[services.nginx.main]
enable = true
```

```toml
# machines.toml
laptop = { role = "laptop" }
w-01 = { role = "worker" }
w-02 = { role = "worker" }
```

Every worker runs the same system, built once. What differs between machines, like their names,
is filled in on each machine when it switches. A machine knows its role from when it was
installed, and `--role` picks another, such as `wrath build --role worker` to see that it still
builds. `wrath check` checks every role.

Anything else in a machine's entry is a value of its own, such as its address. Say what values
machines have, and use them as `${machine.NAME}`:

```toml
# machines.toml
w-01 = { role = "worker", address = "10.0.0.11" }
w-02 = { role = "worker", address = "10.0.0.12" }
```

```toml
# common.toml
[machine.values]
address = { type = "string" }

[networking.networks.cluster]
match = ["eth1"]
dhcp = "no"
addresses = ["${machine.address}/24"]
```

Install records a machine's values on it, and `apply` takes in a changed entry. A machine its
entry gives a `hardware = "NAME"` is built for `hardware/NAME.toml`, also with `--host` from
another machine.

`--host NAME` reaches a machine through starmole when it can, and otherwise with `ssh NAME`. Set
`WRATH_SSH` to give ssh options of your own, as `WRATH_SSH="ssh -F ~/lab/ssh_config"`.

### Seeing how they all are

`wrath machines` asks every machine in `machines.toml` at once:

```console
$ wrath -C . machines
n1     node  release 1042  well
n2     node  release 1041  release 1042 waits: test-1 has 40 minutes left
n3     node  release 1041  not well: etcd.service failed
gpu-1  gpu                 silent, last seen 3h ago

cluster lab: well, 3 of 3 control planes up, n1 leads
```

It reaches them as `--host` does: through starmole when your machine is on the same network as
they are, or else with SSH, as root or through a sudo that asks for no password. Without a
`machines.toml` it asks the machines starmole knows. Through starmole, each decides what you may
see:

```toml
# common.toml
[agent]
allow = [{ from = "group:admins", verbs = ["status", "get"] }]
```

`get` is what services say of themselves, which a cluster's line is made of. `--json` prints it all
as data, each machine's `status --json` included.

To know what happened while nobody looked, have one machine ask them every half minute and remember
what changed:

```toml
# On the machine that keeps watch.
[services.starmole]
enable = true

[services.fleet]
enable = true
```

```console
$ sudo wrath fleet changes
2026-12-23 22:14  n3           runs release 1041, before that release 1040
2026-12-23 22:15  n3           not well: etcd.service failed
2026-12-23 22:15  cluster lab  not well: 2 of 3 control planes up, n1 leads
2026-12-24 02:31  n2           went silent: release 1041
2026-12-24 02:36  n2           answers again: it started again
$ sudo wrath fleet status
n1   release 1041  well, for 14 days
n2   release 1041  well, for 6 hours
n3   release 1041  not well: etcd.service failed, for 10 hours

cluster lab: not well for 10 hours, 2 of 3 control planes up, n1 leads
```

`wrath fleet changes n2` shows one machine or cluster, and it's all kept for 90 days. The machine
asks over starmole as itself, so the others have to let it, here by its name in starmole:

```toml
# common.toml
[agent]
allow = [{ from = "name:watch", verbs = ["status", "get"] }]
```

It holds no key and can change nothing on them.

There's a page with the same, the worst first, once you say who may see it:

```toml
[services.fleet]
viewers = ["group:admins"]
```

It shows what runs where, each cluster and what happened lately, by tag or by what's wrong. It's a
block in the starmole console, and `starmole open watch/wrath-fleet --port 8000` has it in any
browser at `http://localhost:8000`. A viewer sees every machine's line, also of one that wouldn't
answer them itself.

The places in `notify.to` (above) hear when a machine or cluster has been silent or not well for
10 minutes, as `machines_unwell`, and once it's over, as `machines_well`:

```toml
[services.fleet.tell]
after = "10min"
tags = ["server"]      # optional: leave out machines that come and go, such as laptops
```

The JSON has a `text` that says it in a sentence, and `unwell` lists everything that was told of and
is still wrong. In `text`, an `@` or a `<` from a machine can't notify anyone in a chat, and in
`unwell` everything is as the machine said it. A machine that never answered isn't told of.

## Upgrading from a repository

Keep the configuration in a repository and say where machines running it upgrade from:

```toml
[updates]
from = "github:you/machines//framework"   # `//framework`: the directory it's in
automatic = "daily"                         # optional: upgrade on a timer
```

A machine whose configuration says this upgrades from there, however it was installed: from a
URL, or from a clone of the repository on a USB stick. `wrath plan` and `wrath apply` with no
`-C` fetch the newest commit and compare it with what runs, and `wrath status` says which commit
runs. `from` takes a checkout on the machine too, as `path:/home/you/machines/framework`, for a
machine you edit in place. Nothing goes in `/etc/wrath` either way; if an older install left a
copy there, `plan` says nothing reads it. Any command takes the URL directly too:

```sh
wrath plan -C github:you/machines//framework
```

Every system also carries the configuration it was built from, at `/run/system/config`, which
only root may read, with password hashes and the text of files only root may read left out.
Run as root on a machine that follows a repository, `wrath why` and `wrath options` read that
copy, so they work offline and without the repository's token, and explain what runs. Anyone
else, or `-C` with the URL, gets the repository's newest commit.

A machine applies the lock the repository has, so update the lock where you edit the
configuration (`wrath update`, then commit and push) and every machine picks it up. `wrath add`
and `wrath update` on a machine that follows a repository say so instead of changing it.

wrath itself moves the same way. `wrath update wrath` pins its newest commit, and machines build
that version into their next system, or fetch it from a cache, so the wrath on a machine is the
one its lock says. Until the lock pins wrath, a machine keeps the wrath it runs. When the lock
pins a different wrath than the one running, `apply`, `plan` and the other commands that read the
configuration first fetch or build that wrath and run it instead, since the grapes it pins may
need it. A machine whose wrath is too old to read the new grapes builds the new wrath with the
grapes it runs, so it gets there even when no cache has it.

The wrath and grapes a lock pins always go together: `wrath update grapes` moves wrath too when
the new grapes needs a newer one, and `wrath check` refuses a lock whose wrath can't read its
grapes.

With `automatic`, `switch` says what an upgrade does: `auto`, the default, switches when every
change takes effect right away or at the next login, and otherwise makes the new system the one
booted next; `now` always switches, and `boot` always waits for the next boot. With
`reboot = true` the machine reboots for what waits for a boot, as soon as it has it; otherwise wrath
never reboots by itself. A system that didn't boot isn't tried again until you apply it or the
configuration changes. `wrath status` shows how the last automatic upgrade went, and when one fails,
logging in on the console or over SSH says so until an upgrade works again.

A machine can ask checks of your own before it reboots, such as whether storage has caught up since
the last one went down:

```toml
[updates.checks.storage]
run = "storage-synced"
within = "2h"       # 30min when left out
```

`run` is a shell command, run as root with the new system's programs. It exits with 0 to go on, 75
for not yet, and anything else for no. The last line it prints is the reason, which `wrath status`
shows. After "not yet" the upgrade tries again every two minutes, and it fails once a check has said
so for longer than `within`. The next upgrade then asks again. A check that doesn't answer in a
minute counts as not yet. It's asked many times, so it should only look, and change nothing.

`sudo wrath updates check` shows how each one does now, which also helps when you write one. Only
automatic upgrades reboot by themselves, so a reboot by hand asks nobody. Kubernetes nodes ask
their checks more often, see [Upgrade it](kubernetes.md#upgrade-it).

A machine that builds slowly, or can't build, can leave building to a cache with `build = false`
under `[updates]`. An upgrade that would build anything then waits, says what it would build, and
tries again on its next run.

An automatic upgrade that worked then cleans up as `wrath clean` does, keeping the current
generation and the three before it. `keep = 5` under `[updates]` keeps more, and `clean = false`
keeps everything.

While `apply --watch` or any other change to the machine runs, an automatic upgrade waits for it
to finish, and a second `wrath apply` stops at once, saying who is changing the machine.

Automatic upgrades go on whatever the running system came from, so the next one replaces
something you applied by hand, such as a checkout you're trying changes in. Stop the timer while
you try things. It stays stopped until you start it again or the machine boots:

```sh
sudo systemctl stop wrath-upgrade.timer
sudo systemctl start wrath-upgrade.timer
```

A private GitHub repository needs a token that can read it, and so do the private sources its
lock pins. On your own machine wrath uses `GH_TOKEN` or the token `gh auth login` gave it. A
machine upgrading on its own reads one from a secret:

```toml
[updates]
from = "github:you/machines//framework"
automatic = "daily"
token = { secret = "github-token" }

[secrets.github-token]
```

`wrath secret edit github-token` keeps it encrypted next to the configuration, and `wrath status`
on the machine says which token it reads its upgrades with.

### Signed releases

Following the newest commit trusts whoever can push to the repository, and the host for what it
serves. A machine can follow signed releases instead: a record of a commit and the system each
machine runs, signed with SSH keys its configuration lists.

```toml
[updates]
from = "github:you/machines//servers"
automatic = "daily"
signed_by = [
  "ssh-ed25519 AAAA... ci",
  "sk-ssh-ed25519@openssh.com AAAA... you",
]
signatures = 2      # how many of them must sign; 1 when left out
```

With `signed_by`, the machine applies only releases at least `signatures` of those keys signed,
and nothing else. It checks that the repository it fetches at the release's commit is the one
the release was made from, and that what it builds is the system the release pins for it, by
name: its `machines.toml` name, or its hostname. Keys in a file and on a hardware key both work.

Releases are kept on the `wrath-releases` branch of the repository, as `1042.toml` with its
signatures in `1042.toml.sig`, so they're as private as the repository and read with the same
token. `releases = "path:/srv/releases"` keeps them somewhere else.

Making one, from a checkout of that branch:

```sh
wrath -C github:you/machines//servers release make --into releases
ssh-keygen -Y sign -n wrath-release -f ~/.ssh/id_ed25519 < releases/1042.toml >> releases/1042.toml.sig
wrath release check releases/1042.toml
```

`release make` builds every machine of the configuration, as the machines will, and says what
changed for each since the last release, calling out changes to the keys that sign, the caches
it trusts, its secrets and who may reach its agent. Run it once for each configuration in the
repository; machines of the same commit go in the same release until someone signs it.
`release check` says, for each machine, whether it would take the release or how many more
signatures it needs. Commit and push the branch to publish it, and push the systems to the
machines' cache, or let them build.

Different roles can ask for different signatures. Test machines that list only CI's key take
every release CI signs; production machines that need CI's and yours take the ones you've signed
too, and skip the rest:

```toml
# roles/test.toml
[updates]
signed_by = ["ssh-ed25519 AAAA... ci"]

# roles/prod.toml
[updates]
signed_by = ["ssh-ed25519 AAAA... ci", "sk-ssh-ed25519@openssh.com AAAA... you"]
signatures = 2
```

What a machine refuses, it says why in `wrath status` and the upgrade's log: too few signatures,
a release of another repository, one that pins nothing for it, a repository that changed since
the release was made. A release issued later than the machine's clock waits until the clock
catches up. A machine never goes back to an older release than it took, and a machine that was
off for a while applies the newest one it finds. Two different releases under one number are
refused and kept in `/wrath/system/release-evidence`.

A release that turns out bad is stopped with a halt, a small signed file beside it:

```sh
wrath release halt releases/1042.toml --why "etcd loses its data directory"
ssh-keygen -Y sign -n wrath-halt -f ~/.ssh/id_ed25519 < releases/1042.halt >> releases/1042.halt.sig
```

Commit and push both files. Machines then pass that release over and take the newest one that
isn't halted. Those that took it already stay on it and say so in `wrath status` and at login, so
they need a new release to go to, such as one of a revert.

One signature is enough, from any key in `signed_by`. `halted_by` lists keys that can halt releases
and nothing else, for people on call or for monitoring:

```toml
[updates]
halted_by = ["ssh-ed25519 AAAA... oncall"]
```

A halt can't be lifted. If the release was fine after all, make a new one of the same commit and
sign that.

Machines that go first can run a release for a while before they call it good:

```toml
# roles/test.toml
[updates]
automatic = "hourly"
soak = "2h"
```

A release is good on such a machine once it has run that long with everything well: no
unit has failed, the checks in `boot.health` pass, no service says it's unhealthy, and your own
checks in `updates.checks` pass. The machine looks each time its upgrade timer runs, so `automatic`
says how closely it's watched.
Until the release is good, the machine takes no newer one. When something is wrong the time starts
over, and the machine takes the next release as soon as there is one, since that may be the repair.
A reboot starts the time over too, so time spent switched off doesn't count.

`wrath status` says how it's going, such as `release: release 1042 has 40 minutes left before it's
good here`. The agent gives out the last fifty answers as `release`, to callers whose rule allows
`get:release`, and the starmole console shows it to them too.

The other machines wait for those answers with `after`:

```toml
# roles/test.toml
[agent]
allow = [{ from = "tag:prod", verbs = ["get:release"] }]

# roles/prod.toml
[updates]
after = ["test-1", "test-2", "test-3"]
```

The names are those the machines have on starmole. They're asked each time the machine looks for a
release, and more than half have to answer. It takes the newest one that ran well on at least one
of them and that the others call good too. A test machine that skipped a release for a later one
that's good counts as well, since those that look at different times may never run the same one.

So a release that fails on one test machine stops there, and one machine that's switched off holds
nobody up. Until then `wrath status` says what it waits for, such as `release 1042 waits: it's good
on test-1; test-2 has 40 minutes left`.

When a release is good, everyone after the test machines takes it within the hour. To spread them
out, say over how long:

```toml
# roles/prod.toml
[updates]
automatic = "hourly"
after = ["test-1", "test-2", "test-3"]
over = "6h"
```

The six hours count from when the last test machine that answers called the release good. Each
machine has a place of its own in them, another one for each release, and `wrath status` says how
long it has left. So there's time to notice what the test machines didn't, and to halt the release.
Machines look when their upgrade timer runs, so with `automatic = "daily"` nothing is spread.

`release make` refuses what would keep a machine waiting for good: a name in `after` that isn't in
the release, one without `soak` or that lets nobody ask, and machines that wait for each other. It
also refuses a release that takes `soak` from machines others still wait for: change `after` in one
release, and the machines it named in the next.

With several configurations in the repository, make the release for the one that goes first before
the others. In a Kubernetes cluster, name control planes in `after` and never a worker, since a
worker can't go to a new minor version before they have.

When something can't wait, such as a security fix, make the release with `--urgent`. Machines take
it at once, without `soak`, `after` or `over`, but still check its signatures and halts. `wrath
apply` by hand doesn't wait either, and says what it passed over.

To install a machine from a release, so it never takes one older than what it was installed
with, add `--release` to `install`:

```sh
wrath -C github:you/machines//servers install --release --name web-1 --signed-by keys.pub
```

The machine gets the system the release pins, so no hardware profile is made for it here: name its
hardware in the configuration before the release is made.

The releases are checked against keys you hand the installer, never against what the
repository says: those in `--signed-by`, a file with one key per line (`--signatures` says how
many must have signed), or the `updates.signed_by` of the image the installer runs. `--name`
can be left out when releases name only one machine, and `--releases URL` says where they're
kept when it isn't the repository's GitHub branch. With `--signed-by`, only halts signed by
those keys count.

Keys change through releases: a release signed by today's keys can list new ones for the next.
A key a release drops is never trusted again on that machine, even after a rollback. Losing
enough keys to sign means applying a new configuration to each machine by hand.

When no new release has come for 30 days, logins say so, since where releases are kept may be
holding them back. `release_warn = 60` under `[updates]` changes how long.

## Secrets

Secrets are encrypted with [age](https://age-encryption.org) and kept in `secrets/` next to the
configuration, so they can go in git with everything else:

```sh
wrath secret edit api-token    # opens it in $EDITOR, encrypts it again on save
```

```toml
[system]
secret_recipients = ["age1..."]  # who can decrypt: the machine's key, and yours

[secrets.api-token]
owner = "syncthing"

[files."/etc/app/env"]
text = "TOKEN=${secret.api-token}\n"
```

The encrypted files go into the system as they are, and they're only ever decrypted on the
machine, into `/run/wrath/secrets`, by the keys in `secret_identities` (the machine's SSH host key
by default). A file that uses a secret, like `/etc/app/env` above, is filled in there too, so the
plain text never ends up in the store or in a build.

A file you already have, such as an SSH key, goes in with `--from`, and `path` links the
decrypted copy where programs look for it:

```sh
wrath secret edit ssh-key --from ~/.ssh/id_ed25519
```

```toml
[secrets.ssh-key]
owner = "ada"
path = "/home/ada/.ssh/id_ed25519"
```

Some modules say how their secrets are made, so nobody has to think of a password or run
`openssl`. `wrath secret generate` makes those that aren't there yet, and replaces none.

Everyone in `secret_recipients` can decrypt every secret. `recipients` on a secret says who can
instead, to keep it from machines that share the configuration and have no use for it:

```toml
[secrets.signing-key]
recipients = ["age1..."]          # the build server's key, and yours
```

`wrath secret rekey` encrypts what's there again, to whoever the configuration says now.

## Completion in your editor

```sh
wrath options --editor
```

Run in a configuration, this lets an editor complete its options, explain them and mark mistakes
as you type. The editor needs a TOML language server, such as [taplo](https://taplo.tamasfe.dev).
Each file gets a first line that names its schema:

```toml
#:schema ./.wrath-schema/config.json
[system]
hostname = "framework"
```

Commit that line. The schemas in `.wrath-schema` stay out of version control, so run the command
again in a fresh checkout, or after adding a file. `wrath check` and `wrath update` keep them up to
date with the options your grapes has. A file you include from elsewhere in the configuration can
have the same line, with the path from where it is.

Programs' own settings, such as `programs.git.settings`, aren't completed, since wrath passes them
on as they are. It works the same for a project's `wrath.toml` and a home's `home.toml`.

## Checking before applying

`wrath check` evaluates the configuration and reports every error with its file and line,
without building anything. It's fast (tens of milliseconds), so it's handy in an editor hook or
before committing. In CI, `wrath check --locked` also fails when the lock is missing a pin,
instead of adding it.
