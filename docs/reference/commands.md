<!-- Made by `wrath dev docs` from the code. Don't edit it by hand. -->

# Commands

## Options every command takes

- `-C, --config <DIR|URL>`: The configuration to act on: a directory, or a URL such as `github:owner/repo//dir`, read as it is [default: the system's, in /etc/wrath]
- `--home`: Act on your home of your own, wherever the command runs
- `--system`: Act on the system's configuration, wherever the command runs
- `--role <NAME>`: The role to act as, for a configuration with kinds of machines in `roles/`
- `--hardware <NAME>`: The hardware profile to build for, from `hardware/`, or grapes' as `grapes:NAME`
- `--json`: Print data as JSON instead of text, where a command supports it
- `-v, --verbose`: Show everything each build prints, as it prints it, and how long each step took
- `--source <NAME=DIR>`: A source read from a directory instead of where the lock pins it, for this command only, such as `grapes=../grapes` to work on grapes beside a configuration
- `--locked`: Write no lock: fail where the configuration's lock or a recipe's would change, as CI wants
- `--cache <URL>`: A binary cache to fetch builds from before building them: a directory or an http(s) URL
- `--cache-key <KEY>`: A key whose signature on what a cache holds is trusted, as `wrath cache key` printed it
- `--offline`: Ask no cache for anything: build what isn't here, and plan without saying what a cache has

## `wrath status`

Show what's running and whether it matches the configuration

```text
wrath status [OPTIONS]
```

- `--inventory`: Show the machine's hardware instead: everything it can tell about itself
- `--profile`: With `--inventory`, a hardware profile for this machine, made from what grapes has for its parts, for `hardware/NAME.toml`

## `wrath plan`

Show what would change going to the configuration from the running system

```text
wrath plan [OPTIONS]
```

- `--against <AGAINST>`: A configuration, or a `model.json`, to compare against instead of the running system
- `--fresh`: Compare against nothing, so everything is new
- `--host <NAME>`: Compare against what another machine runs, reached through starmole or `ssh NAME`

## `wrath apply`

Switch to the configuration, locking its packages first, and say when it takes effect

```text
wrath apply [OPTIONS] [SYSTEM]
```

- `[SYSTEM]`: A system that is already built, such as one `build` made for this machine elsewhere
- `--host <NAME>`: Build here and switch another machine, reached through starmole or `ssh NAME`
- `-y, --yes`: Switch without asking first
- `--watch`: Keep watching: try each save, by itself when it only changes settings (for a home, its files), until Ctrl-C
- `--boot`: Make it the system booted next, without switching to it now
- `--automatic`: Upgrade from what the system follows, as `updates.switch` says, and keep how it went; what `wrath-upgrade.timer` runs
- `--no-guards`: Switch without asking the modules that have a say first, such as Kubernetes, which waits for other nodes
- `--ignore-hardware`: Switch even though this machine doesn't fit its hardware profile's `[matches]`

## `wrath try`

Switch to the configuration for a while, then back unless you `wrath keep` it

```text
wrath try [OPTIONS] [SYSTEM]
```

- `[SYSTEM]`: A system that is already built
- `--host <NAME>`: Build here and try it on another machine, reached through starmole or `ssh NAME`
- `--for <DURATION>`: How long to try it, such as 90s, 5m or 1h
- `--boot`: Try it at the next boot instead: the boot loader starts it once, and the boot after starts the current generation again unless you `wrath keep` it
- `-y, --yes`: Switch without asking first
- `--ignore-hardware`: Switch even though this machine doesn't fit its hardware profile's `[matches]`

## `wrath keep`

Keep the system being tried as the current generation

```text
wrath keep [OPTIONS]
```

- `--host <NAME>`: Keep what another machine tries, reached through starmole or `ssh NAME`

## `wrath build`

Build the configuration's system, or the packages you name, and print where each is; `--role` builds another of the configuration's roles

```text
wrath build [OPTIONS] [PACKAGES]...
```

- `[PACKAGES]...`: Packages to build instead of the system, such as `jq`
- `--all`: Every package grapes has a recipe for, instead of the system, as a cache's builder does
- `--image`: A disk image of the system, to write to a USB stick or boot in a VM
- `--netboot`: What a machine boots the system from over the network, running it from memory: a directory with a kernel, an initrd and an iPXE script that starts them
- `-o, --link <PATH>`: Link what was built at this path, or in this directory under its own name; an image, or what boots over the network, is moved there instead
- `--check`: Then check each package: no build logs among what it installs, its smoke commands, and its own tests in a build of it thrown away
- `--kernel-option <KERNEL_OPTIONS>`: A kernel option for what boots, instead of the screen and serial consoles
- `--with-configuration`: Put the configuration in /etc/wrath of what boots, so wrath on it can plan

## `wrath history`

Show the system's generations; with one, what changed in it, and with two, between them

```text
wrath history [OPTIONS] [GENERATION]...
```

- `[GENERATION]...`: A generation, or two to compare

## `wrath clean`

Remove old generations and what only they used, and what builds left behind, such as disk images

```text
wrath clean [OPTIONS]
```

- `--keep <KEEP>`: How many generations before the current one to keep
- `--unused-for <DURATION>`: Keep what builds used within this long on a builder, and on a machine the packages people asked for, such as 14d or 12h
- `-y, --yes`: Remove them without asking first
- `--raw`: Also remove what packages still in use were built from before their fix-ups; a newer wrath then builds them again where it would have fixed them up again

## `wrath rollback`

Switch back to the previous generation, or to generation N

```text
wrath rollback [OPTIONS] [N]
```

- `[N]`: The generation, as `wrath history` numbers it
- `--host <NAME>`: Switch another machine back, reached through starmole or `ssh NAME`

## `wrath run`

Run a package's program without installing it

```text
wrath run [OPTIONS] <PACKAGE> [ARGS]...
```

- `<PACKAGE>`: The package, such as `jq`
- `[ARGS]...`: Arguments for the program, after `--`

## `wrath up`

Run a project's services until you stop them

```text
wrath up [OPTIONS]
```

## `wrath shell`

Start a shell with packages, without installing them; in a project, with its packages and environment too

```text
wrath shell [OPTIONS] [PACKAGES]... [COMMAND]...
```

- `[PACKAGES]...`: The packages, such as `jq` and `ripgrep`
- `--export <FORMAT>`: Print what to change for the project's environment here, for a shell hook, an editor or an agent; it never waits on a build
- `--hook <SHELL>`: Print a hook for a shell's startup file that loads the project's environment at each prompt
- `--status`: Print one short line for a prompt: the project, and whether its environment is building
- `--allow`: Let hooks load this project's environment, with the sources it has now
- `--revoke`: Stop hooks loading this project's environment
- `[COMMAND]...`: A command to run with the packages instead of a shell, after `--`

## `wrath add`

Add packages to the configuration and lock them

```text
wrath add [OPTIONS] <PACKAGES>...
```

- `<PACKAGES>...`: The packages, such as `jq` and `ripgrep`
- `--user <USER>`: Add them to this user's packages in the system's configuration

## `wrath remove`

Remove packages from the configuration

```text
wrath remove [OPTIONS] <PACKAGES>...
```

- `<PACKAGES>...`: The packages, as the configuration names them
- `--user <USER>`: Remove them from this user's packages in the system's configuration

## `wrath install`

Lay out a machine's disks and install the configuration on them, from a live system

```text
wrath install [OPTIONS]
```

- `--answers <FILE>`: Answers to install from, in place of a configuration: the machine's name, disk and user, from which install writes a configuration of the machine's own
- `--disk <DEVICE>`: A disk to install on, as `NAME=/dev/...` for the configuration's disk NAME, or just the device when it has one disk. Repeat it for a disk with several devices. Without it, the machine's disks are matched to what the configuration describes
- `--name <NAME>`: The machine's name, recorded on it
- `--passphrase-file <FILE>`: A file with the disks' passphrase, instead of asking for it
- `--identity <FILE>`: An age identity that decrypts the machine's keys under `secrets/machines/NAME`; without it, install asks for the passphrase `wrath secret machine` encrypted them to
- `--key-passphrase-file <FILE>`: A file with that passphrase, instead of asking for it
- `--join <FILE>`: A starmole invite, from `starmole invite --name NAME --replace`, that the new system joins its network with when it first starts
- `--host <NAME>`: Install another machine, booted from a live system and reached through starmole or `ssh NAME`: the system is built here and sent with the machine's keys, decrypted here
- `--target <TARGET>`: Where the new system is mounted while it's installed
- `--wipe`: Erase disks that have partitions already
- `--built <PATH>`: A system already built and in /wrath/store, to install instead of building one [default: the one an image of a configuration with disks carries to install]
- `--reboot`: Reboot the machine once it's installed, into what was installed
- `-y, --yes`: Go ahead without asking
- `--release`: Install the newest signed release of the configuration `-C URL` names that passes for this machine, which then takes nothing older; checked against the keys the system this runs lists in `updates.signed_by`, or `--signed-by`
- `--signed-by <FILE>`: A file of public keys, one per line, to check releases against instead
- `--signatures <SIGNATURES>`: How many of those keys must have signed a release
- `--releases <URL>`: Where releases are kept, when it isn't the releases branch of the GitHub repository and the system this runs doesn't say

## `wrath update`

Move sources to their newest versions and lock them

```text
wrath update [OPTIONS] [SOURCES]...
```

- `[SOURCES]...`: Sources to update, such as `wrath` [default: all of them]
- `--list`: Only show each source: what it follows, where it's pinned and how old that is

## `wrath check`

Check the configuration for errors, without building it, and pin what's new in it

```text
wrath check [OPTIONS]
```

## `wrath options`

Show the options there are, with their types, defaults and docs

```text
wrath options [OPTIONS] [PREFIX]
```

- `[PREFIX]`: Only the options under this one, such as `services.nginx` or `users.john`
- `--schema`: Print them as a JSON Schema for editors, of the whole configuration or of a file whose options start at the prefix, such as `users.john` for `users/john.toml`
- `--editor`: Set editors up to complete, check and explain this configuration's files: write its schemas to `.wrath-schema` and name them in each file's first line. Needs an editor that runs a TOML language server, such as taplo
- `--project`: The options of a project, `wrath.toml`, instead of a system's

## `wrath search`

Find packages by name and description, in the grapes the configuration pins

```text
wrath search [OPTIONS] [TERMS]...
```

- `[TERMS]...`: Words each package found has in its name or description [default: list them all]

## `wrath why`

Show where an option's value, a file, a package or the caches (`caches`) come from

```text
wrath why [OPTIONS] [OPTION]
```

- `--all`: Explain every option
- `[OPTION]`: An option or table of options, a file such as `/etc/nginx/main.conf`, a package, or `caches` or `caches.NAME`

## `wrath secret`

Edit secrets and encrypt them to the machine and the people who manage it

```text
wrath secret <COMMAND>
```

## `wrath secret edit`

Open a secret in $EDITOR and encrypt it again, or create it

```text
wrath secret edit [OPTIONS] <NAME>
```

- `<NAME>`: The secret, as declared under `[secrets.<name>]`
- `--from <FILE>`: Replace it with this file, such as `~/.ssh/id_ed25519`, or `-` for stdin, instead of opening it
- `--identity <IDENTITY>`: A private key that decrypts the secrets [default: ~/.ssh/id_ed25519]

## `wrath secret generate`

Make the secrets nobody has to pick, such as a cluster's keys, that aren't made yet, as the modules that use them say how

```text
wrath secret generate [OPTIONS]
```

## `wrath secret rekey`

Encrypt every secret, and every machine's keys, again to the current recipients, such as after adding a machine

```text
wrath secret rekey [OPTIONS]
```

- `--identity <IDENTITY>`: A private key that decrypts the secrets [default: ~/.ssh/id_ed25519]

## `wrath secret recipients`

Print this home's key on this machine, to add to its `secret_recipients`

```text
wrath secret recipients [OPTIONS]
```

## `wrath secret machine`

Make the keys a machine doesn't have yet, kept encrypted in `secrets/machines/NAME`: its SSH host key, made before installing it so its secrets decrypt from its first boot, and its Secure Boot keys

```text
wrath secret machine [OPTIONS] <NAME>
```

- `<NAME>`: The machine, as `wrath install --name` or its hostname calls it
- `--passphrase-file <FILE>`: A file with the passphrase install asks for, instead of asking for it here

## `wrath cluster`

Make clusters of machines that are running, and let machines in or take them out

```text
wrath cluster [ARGS]...
```

- `[ARGS]...`: What `wrath cluster --help` lists

## `wrath unlock`

How the machine's encrypted disks unlock, such as enrolling its TPM again

```text
wrath unlock <COMMAND>
```

## `wrath unlock enroll`

Let the TPM unlock the disks again, as the machine boots now: it asks for the disks' passphrase once, replaces their TPM key and records their volume keys, which the images a machine with Secure Boot signs pin them to. For when a boot measured differently and asked for the passphrase

```text
wrath unlock enroll [OPTIONS]
```

## `wrath unlock recovery`

Make a new recovery key for each encrypted disk, replacing the old, and keep them as `unlock.recovery` says. It asks for the disks' passphrase once

```text
wrath unlock recovery [OPTIONS]
```

## `wrath unlock recovery-key`

Show the recovery keys a machine keeps on its ESP, decrypted with an admin's key, from any machine

```text
wrath unlock recovery-key [OPTIONS]
```

- `--from <FROM>`: The ESP, mounted, or the file on it
- `--identity <IDENTITY>`: A private key that decrypts them [default: ~/.ssh/id_ed25519]

## `wrath release`

Make signed releases, which machines that list signers follow

```text
wrath release <COMMAND>
```

## `wrath release make`

Build every machine of the configuration `-C` names, fetched as machines fetch it, and write a release of them into a checkout of the releases branch, to sign and push

```text
wrath release make [OPTIONS]
```

- `--into <DIR>`: The checkout of the releases branch
- `--urgent`: Have machines take it at once, without waiting for each other or for the one before to be good

## `wrath release halt`

Write a halt of a release beside it, to sign and push, so machines pass the release over

```text
wrath release halt [OPTIONS] <FILE>
```

- `<FILE>`: The release, such as `releases/1042.toml`
- `--why <TEXT>`: What's wrong with it, in a line, which machines show

## `wrath release check`

Say who signed or halted a release, and which machines would take it

```text
wrath release check [OPTIONS] <FILE>
```

- `<FILE>`: The release, such as `releases/1042.toml`, with its signatures beside it

## `wrath cache`

Sign and push builds to a binary cache, which machines then fetch from

```text
wrath cache <COMMAND>
```

## `wrath cache key`

Make a key to sign builds with, and print the public key machines trust it by

```text
wrath cache key [OPTIONS] <NAME> <FILE>
```

- `<NAME>`: The key's name, which a cache files what it signs under, such as `home-1`
- `<FILE>`: Where to keep the key, which only whoever pushes should be able to read; a key already there is kept, and its table printed again
- `--url <URL>`: Where machines will fetch from, for the configuration this prints

## `wrath cache push`

Push everything built here to a cache, signed, that it doesn't have yet

```text
wrath cache push [OPTIONS] <CACHE>
```

- `<CACHE>`: The cache: a directory
- `--key <KEY>`: The key to sign with, as `wrath cache key` made it
- `--current`: Only what grapes builds today, as `build --all` would, and its seed; a cache's builder pushes this, leaving out older builds still kept here

## `wrath cache clean`

Remove from a cache what `push --current` wouldn't push now and wasn't pushed lately, keeping what those builds refer to

```text
wrath cache clean [OPTIONS] <CACHE>
```

- `<CACHE>`: The cache: a directory `wrath cache push` filled
- `--newer-than <DURATION>`: Also keep what was pushed within this long, such as 30d
- `-y, --yes`: Remove it without asking first

## `wrath cache serve`

Serve a cache in a directory over HTTP, for machines on the network to fetch from

```text
wrath cache serve [OPTIONS] <CACHE>
```

- `<CACHE>`: The cache: a directory `wrath cache push` filled
- `--listen <LISTEN>`: The address and port to listen on

## `wrath machines`

Say how each machine is and what it runs, or accept, reset and remove them

On its own it asks every machine `machines.toml` lists, or without one those starmole knows, all at once, and says how the clusters they make are.

```text
wrath machines <COMMAND>
```

## `wrath machines pending`

List the machines that joined starmole with an enrolment invite, with their hardware and the machine in `machines.toml` each looks like

```text
wrath machines pending [OPTIONS]
```

## `wrath machines accept`

Give a machine a name and a role in `machines.toml`, with the firmware UUID its agent reports; `--role` picks the role, and `--hardware` a profile instead of one made from what the machine has, in `hardware/`

```text
wrath machines accept [OPTIONS] <MACHINE>
```

- `<MACHINE>`: The machine, as starmole names it, such as `pending-3f9a12bc04`
- `--as <NAME>`: Its name in `machines.toml`

## `wrath machines remove`

Revoke a machine's starmole key and take it out of `machines.toml`; `--wipe` has it erase its disks and its sealed identity through base first

```text
wrath machines remove [OPTIONS] <NAME>
```

- `<NAME>`
- `--keep-key`: Leave its starmole key alone, for a machine starmole doesn't know
- `--wipe`: Have the machine erase its disks and its sealed identity, and power off
- `--signing-key <FILE>`: The SSH key to sign the request with, one the machine lists in `agent.reset_signed_by`
- `-y, --yes`: Go ahead without asking

## `wrath machines reset`

Have a machine erase its data disks and come back through base, keeping its identity and name: as a pending machine for `install --host`, or with `--install` installed by base

```text
wrath machines reset [OPTIONS] <HOST>
```

- `<HOST>`: The machine, by its name or as SSH reaches it
- `--clean`: Discard every block of the data disks, not only their keys
- `--install`: Have base install the system the machine runs now, which signs in by its identity
- `--signing-key <FILE>`: The SSH key to sign the request with, one the machine lists in `agent.reset_signed_by`
- `-y, --yes`: Go ahead without asking

## `wrath dev`

Commands for working on wrath itself

```text
wrath dev <COMMAND>
```

## `wrath dev test`

Run scenario files, compare bad configs with their golden errors, check module renders, or show which acceptance scenarios pass

```text
wrath dev test [OPTIONS] [FILES]...
```

- `[FILES]...`: Scenario files to run; directories of bad configs or module cases to compare with what they expect; or `acceptance`, or one milestone in it such as `acceptance/m2`
- `--determinism [<DIR>]`: Check that the modules in this directory [default: the set in use's] render the fixture configs byte for byte the same across fresh interpreters and module orders
- `--configs <CONFIGS>`: Configurations for --determinism
- `--bless`: Write the actual errors of bad configs as their expected errors
- `--image <IMAGE>`: Run VM scenarios against this built image instead of building one
- `--run-reproduction`: After a failure, run the printed reproduction and report whether it fails the same way

## `wrath dev docs`

Write the reference pages in docs/reference from the code: commands, options, module API

```text
wrath dev docs [OPTIONS]
```

- `--check`: Fail when a page differs from what the code says, instead of writing it

## `wrath dev lint`

Point out recipes that write a target's name, such as `x86_64`, where a placeholder says it, and record what each recipe's style makes where its lock doesn't yet

```text
wrath dev lint [OPTIONS] [PACKAGES]...
```

- `--redundant`: Also list dependencies another listed one already brings, for information; this builds what isn't built yet
- `[PACKAGES]...`: With `--redundant`, only these recipes [default: every recipe]

## `wrath dev repro`

Build packages a second time, in a VM whose clock is a year ahead, as another user on fewer cores, and say which come out different [default: every recipe, writing a report to grapes' results/reproduce.md]

```text
wrath dev repro [OPTIONS] [PACKAGES]...
```

- `[PACKAGES]...`: Only these recipes
- `--here`: Build the second time here, with libfaketime's clock where a build can load it, for a machine that can't run a VM

## `wrath dev seed`

Work on the seed, the prebuilt compilers every build starts from

```text
wrath dev seed <COMMAND>
```

## `wrath dev seed check`

Build the toolchain and check it stands on its own: nothing refers to the seed, and a C and a C++ program run without /usr

```text
wrath dev seed check [OPTIONS]
```

## `wrath dev seed pack`

Pack the toolchain and what it needs into a new seed, and print its hash for seed.pin

```text
wrath dev seed pack [OPTIONS]
```

## `wrath dev seed addresses`

Print where every package lands, to compare what two seeds build

```text
wrath dev seed addresses [OPTIONS]
```

## `wrath dev outdated`

Compare each recipe's version with upstream's newest release

```text
wrath dev outdated [OPTIONS]
```

- `--all`: List every recipe, including those that are current or couldn't be checked

## `wrath dev keys`

Print every recipe's key, as `ID KEY` lines, to compare what a change to recipes or the builder rebuilds

```text
wrath dev keys [OPTIONS]
```

## `wrath dev model`

Print the configuration's model as JSON

```text
wrath dev model [OPTIONS]
```

## `wrath setup`

Set up a Linux machine without a wrath system for homes of their own: the store, wrath at /wrath/bin/wrath, the agent, and PATH. Run it with sudo; again to upgrade

```text
wrath setup [OPTIONS]
```

- `--remove`: Take away what setup made, leaving the store
- `--single-user`: Give the store to whoever ran sudo, with no agent
- `--allow <USER>`: Someone else who may get packages and keep a home through the agent
- `--grapes <URL>`: The grapes packages named alone, such as `jq`, come from: a URL, at its newest commit, or `URL/COMMIT` [default: the one pinned already, or the newest grapes]
