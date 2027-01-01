# Getting started

The quickest way to see wrath is to describe a small machine, build a disk image of it and boot
that in a VM. Nothing on your own machine changes, and it takes about ten minutes, most of it
waiting for wrath to compile and the first packages to download.

## What you need

A Linux machine on x86_64 with KVM, and these on it:

- Rust 1.89 or later, to build wrath itself
- bubblewrap, curl, git, tar, xz and util-linux, which the builder uses to fetch and build in a
  sandbox
- dosfstools, mtools and e2fsprogs, to make the disk image
- QEMU and OVMF (UEFI firmware for QEMU), to boot it

If you use [devenv](https://devenv.sh), `devenv shell` in the repository has all of it, and sets
`$OVMF` to the firmware. It also sets `WRATH_GRAPES`, for working on grapes itself, so run
`unset WRATH_GRAPES` in that shell to follow along here.

Clone wrath and build it:

```sh
git clone https://github.com/wrath-os/wrath
cd wrath
cargo build --release
```

There are no releases yet, so commands below run `./target/release/wrath` from the checkout.

Packages and modules come from [grapes](https://github.com/wrath-os/grapes), a repository of its own
that a configuration's lock pins like any other source. To change something in it, clone it too, and
add `--source grapes=../grapes` to a command, or set `WRATH_GRAPES` to the checkout for all of them.

## Describe a machine

A configuration is just a directory with a `system.toml` in it. Make one somewhere, like so:

```toml
# ~/my-machine/system.toml
packages = ["ripgrep"]

[system]
hostname = "playground"

[users.me]
extra_groups = ["wheel"]
# The password hash for logging in. Make your own with `openssl passwd -6`.
initial_hashed_password = '$6$...'
```

`wrath check` reads it and tells you if anything's wrong, without building anything. It also writes
`wrath.lock` next to it, which pins grapes, and through grapes every package's version. Run it before
the first build, since that needs the lock:

```console
$ ./target/release/wrath -C ~/my-machine check
config /home/me/my-machine
no errors: 239 options, 46 packages, wrath unpinned until `wrath update wrath`, model a903570153d79810
pinned grapes
```

46 packages for one in the file? Those are what any system needs (systemd, a shell, sudo and so
on), plus ripgrep. The system runs wrath too, so pin which one:

```sh
./target/release/wrath -C ~/my-machine update wrath
```

Typo an option and you get the line and a suggestion:

```console
$ ./target/release/wrath -C ~/my-machine check
config /home/me/my-machine
error: unknown option `system.hostnme`
 --> /home/me/my-machine/system.toml:4:1
  |
4 | hostnme = "playground"
  | ^^^^^^^ no option with this name
  = help: did you mean `hostname`?
```

## Build an image

```sh
./target/release/wrath -C ~/my-machine build --image -o playground.img
```

The first time, this fetches what the system needs from wrath's public cache, about 700 MB, and
builds the wrath you pinned. That's about three minutes on a fast machine and connection. What the
cache doesn't have is built from source. After that only what changed is fetched or built, and a
small change takes seconds. `-v` shows everything the builds print, if you want to watch.

`playground.img` is a link to the image in wrath's store, so don't edit it in place. The
`-snapshot` below keeps QEMU from writing to it.

## Boot it

```sh
qemu-system-x86_64 -enable-kvm -m 2G -smp 2 -bios "$OVMF" \
  -drive file=playground.img,format=raw,if=virtio -snapshot -nographic
```

`$OVMF` is the firmware file, something like `/usr/share/edk2/x64/OVMF.fd` or
`/usr/share/OVMF/OVMF.fd` depending on your distribution. After a few seconds you get a login
prompt on the console:

```text
playground login: me
Password:
$ rg --version
ripgrep 14.1.1
$ wrath status
```

`Ctrl-a x` quits QEMU.

## Change something

Keep a copy of the configuration as it is, to compare with:

```sh
cp -r ~/my-machine ~/my-machine-before
```

Then add a package and a service to `system.toml`:

```toml
packages = ["ripgrep", "jq"]

[services.ssh]
enable = true
```

`wrath plan` compares with the system the machine runs. This machine doesn't run wrath, so a
plain `wrath plan` here compares with nothing and lists everything as new (`--fresh` does that
on purpose). `--against` compares with another configuration instead:

```console
$ ./target/release/wrath -C ~/my-machine plan --against ~/my-machine-before
config /home/me/my-machine
model 963c672fb03996f3
options
  ~ networking.firewall.allowed_tcp_ports: [] -> [22]
  ~ packages: ["ripgrep"] -> ["jq", "ripgrep"]
  ~ services.ssh.enable: false -> true
  ...
packages
  + jq (tier: live)
files
  ~ /etc/nftables.conf (tier: live)
  + /etc/ssh/sshd_config (tier: live)
  ...
units
  ~ nftables.service (tier: live)
      reloads: /etc/nftables.conf changed
  + sshd.service (tier: live)
15 changes, tier: live
```

Build the image again and boot it, and the new one has both. Only jq, OpenSSH and the bits that
tie the system together are new this time.

On a real machine you don't rebuild images, of course. You run `wrath apply`, which shows the
plan, asks, and switches the running system. That's what [Setting up a machine](setting-up.md)
is about.

## What next

- [How it works](how-it-works.md), for what just happened under the hood.
- `wrath options` lists every option there is, and `wrath options services.ssh` the ones under
  it.
- [Desktops and servers](desktops-and-servers.md), for a desktop, the network, backups and
  services.
- [Installing](installing.md), to put it on a real machine.
- [Your first cluster](first-cluster.md), to make three machines a Kubernetes cluster.
