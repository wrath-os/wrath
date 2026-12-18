# 0069: The first install: answers, then a configuration of your own

Status: accepted, 2026-12-18.

## Context

`wrath install -C CONFIG` installs a configuration someone already wrote. A new user has none,
and roadmap step 6 asks for a machine that goes from the installer to a working desktop with no
editing, and leaves a configuration that's theirs to change afterwards.

Most of what that needs is there. The installer image boots anywhere and carries ZFS, btrfs,
cryptsetup and the TPM tools. Install lays out disks, encrypts them, enrols the TPM and builds
what a configuration says. Since 0068 it makes a hardware profile from the inventory when the
configuration names none. What's missing is the step before: a few answers turned into a
configuration.

Unattended installs (step 8) want the same thing without a person, so the answers can't live only
in a user interface.

## Decision

### An answers file

`wrath install --answers FILE` installs from answers in place of a configuration:

```toml
hostname = "framework"
disk = "/dev/nvme0n1"
timezone = "Europe/Stockholm"
locale = "en_US.UTF-8"
keyboard = "se"
desktop = "niri"                # or "none", for a server
encryption = "tpm"              # "tpm", "passphrase" or "none"
filesystem = "btrfs"            # or "zfs"

[user]
name = "ann"
full_name = "Ann"
password = "$6$..."             # a hash, never the password
ssh_keys = []

[caches.own]                    # in place of the public cache, as in a configuration
url = "https://cache.example.org"
keys = ["own-1:..."]
```

Every key but `disk` and `user` has a default, so a few lines install a machine. Unknown keys,
wrong types and names that can't be names are errors that point at the line.

### The configuration it writes

Install writes a configuration from the answers: `system.toml` from a template in grapes
(`templates/desktop.toml` or `templates/server.toml`), so the desktop it starts with improves with
grapes and not with wrath; `hardware/<hostname>.toml` from the inventory as 0068 makes it; and a
lock pinning the wrath and grapes the installer was built with, so it builds with what the
installer carries. Then it installs that configuration as `wrath install -C` would. Nothing
about the answers is special after this point, so the plan, the build and the boot are the ones
every machine gets.

The configuration goes where every machine's does, `/etc/wrath`, as a git repository with one
commit, owned by the user, and `~/system` leads to it. Changing the machine is editing `~/system`
and running `wrath apply`, as everywhere else, and nothing in it needs root to edit or commit.
`/etc/wrath` is kept by the system already, and a link from the home is there whenever the home
is, where a link the other way would need the home mounted first. Git, since almost everyone has
it; `jj git init --colocate` makes it a jj repository too. The answers file isn't kept.

The password stays out of the configuration, which is meant to be pushed. Install writes its hash
to the installed system's `/etc/shadow`, as `passwd` would, and the first boot keeps it as it
keeps any password the machine has.

### Asking

`wrath install` with no `-C` and no `--answers`, on a terminal, on a machine whose own
configuration has no disks (the installer), asks the questions one at a time, with defaults: the
largest disk that isn't in use, btrfs, a desktop, `wrath`, UTC, `us`. The password is typed twice
and hashed, and the disks' passphrase is asked with the rest, so the one-key yes before the disk
is erased is the last thing asked. It writes the answers to `/tmp/wrath-answers.toml`, without
the passphrase, so what wasn't asked, such as no encryption, can be changed and the install run
again with `--answers`. Plain prompts work on a serial console and over SSH, and the installer's
login screen says to run `wrath install`.

A graphical setup on the installer image comes later, as another way to write the same file.

### Defaults

The whole disk with a 1G ESP, LUKS unlocked by the TPM with the passphrase as recovery, btrfs
with subvolumes for the root, the store and homes. ZFS and no encryption are answers. FIDO2 and
several disks are for a written configuration.

## Rejected

- A full-screen interface first. It's more code than the questions are, and plain prompts work
  everywhere a full-screen one does.
- Keeping the answers as the configuration. They'd be a second format that does what TOML
  configurations already do, and the user would outgrow it on their first edit.
- Writing the template in wrath. What a desktop starts with changes with grapes' modules.
- The configuration in `~/machines/<hostname>`, ready for more machines. Most people have one,
  and moving the files into a fleet repository later is easy.
- The password as a secret. There's no host key to encrypt it to before the first boot, and
  install can write it to the disk instead.

## Open

- What the desktop template turns on beyond what's there: fingerprint when there's a reader.
- The keyboard: the answer sets the desktop's layout, and the console keeps its own until
  `system.keymap` is set, since the two name layouts differently.
- Machines that keep `/etc` in a state path (a root in memory) get their accounts from what the
  last boot saved, which install doesn't write yet.
