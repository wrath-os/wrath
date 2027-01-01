# wrath

wrath is a Linux distribution you describe in a few TOML files. You write down what a machine
should be - packages, users, services, disks, settings - and wrath builds that system and
switches the machine to it. It works for one laptop, and for a fleet of servers with Kubernetes on
them. Something like:

```toml
# /etc/wrath/system.toml
packages = ["git", "jujutsu", "ripgrep"]

[system]
hostname = "framework"

[users.john]
extra_groups = ["wheel"]

[services.ssh]
enable = true
```

```console
$ wrath plan
system /etc/wrath (framework)
packages
  + ripgrep (tier: live)
1 change, tier: live
$ wrath apply
```

Every change shows you a plan first, and the plan says when each part takes effect: right away,
at your next login, or after a reboot. Every system you've switched to is kept as a generation, so
going back is `wrath rollback`.

## For a fleet

Servers are described the same way. A role says what a machine does, such as being a Kubernetes
node, and a list says which machines there are. Blank ones can install over the network, and one
command makes a cluster of them:

```console
$ wrath machines accept pending-3f9a12bc04 --as n1
$ wrath install --host pending-3f9a12bc04 --join n1.invite --reboot
$ wrath cluster create lab n1 n2 n3 --keys-for ~/.ssh/id_ed25519.pub
$ wrath machines
n1  node  generation 1  well
n2  node  generation 1  well
n3  node  generation 1  well

cluster lab: well, 3 of 3 control planes up, n1 leads
```

- Kubernetes comes from packages your lock pins, like everything else. Nodes upgrade one at a time
  by themselves, and move their pods away before a reboot.
- Machines can follow [signed releases](setting-up.md#signed-releases) from your repository. Test
  machines go first, and the others wait until those have been well for a while. A release that
  turns out bad can be halted.
- `wrath plan --host n1` and `wrath apply --host n1` do for another machine what they do here.

[Your first cluster](first-cluster.md) goes from blank machines to an app that stays up when you
switch one off. So far all of this has been tested in VMs, see [Status and security](status.md).

## Why I built it

There are lots of ways to run Linux these days. Some systems are declarative, built from a
description you keep in a repository. Some are immutable, so the running system can't drift from
what was built. A few can even switch between those immutable states while running, without a
reboot. I love all of those ideas, and wrath is my take on putting them together in a way that
feels good to use every day.

What I care about:

- A configuration is TOML, easy to read and write. Set the same option to two different values
  in two files and you get an error pointing at both lines.
- Errors point at what you wrote. Modules, the code that turns options into files and services,
  are Starlark: a small, Python-like language that's type checked, so `wrath check` catches a
  mistake before anything builds.
- You see what happens before it happens: `wrath plan` lists every change and its tier, and
  `wrath apply` switches the running machine when it can and tells you when a reboot is needed.
- A machine can follow a configuration repository and upgrade itself on a timer, fetching what's
  already built from a cache. A generation that fails to boot three times falls back to the last
  one that worked.
- wrath has its own hermetic builder and store. Packages build from source in a sandbox, each
  one ends up in `/wrath/store` under a name made from what it contains, and the lock pins every
  source, so the same configuration gives you the same system.
- The same commands and the same TOML describe a whole machine or a single project's
  development environment.

The packages and modules live in their own repository,
[grapes](https://github.com/wrath-os/grapes), pinned in your lock like any other source.

## Where it is

It's early. It runs on x86_64, almost 700 packages build (enough for a niri desktop, development
tools, servers and the usual command line things), and it's running on my Framework desktop,
installed from a USB stick onto encrypted disks that unlock with the TPM. That machine follows its
configuration from a private repository and upgrades itself, wrath included.

There's a public cache, so most of what you install is fetched and not built. What's still missing:
releases you can download, aarch64, and a lot of packages.

[Status and security](status.md) says what's been tested, what can change, and how security fixes
reach a machine.

## Where to go next

- [How it works](how-it-works.md), if you want to know what's going on before trying it.
- [Getting started](getting-started.md), to boot it in a VM.
- [Installing](installing.md), to put it on a machine, and [Disks and encryption](disks.md) for
  how its disks are laid out.
- [Desktops and servers](desktops-and-servers.md), for what most machines need.
- [Your first cluster](first-cluster.md), for Kubernetes on a few machines, or
  [A cluster over the network](netboot-cluster.md) without a USB stick.

## Thanks

wrath is inspired by a lot of tools and the people behind them, and I've learned something from
every one of them. [Starlark](https://github.com/facebook/starlark-rust) (the Rust
implementation) runs the modules. Thank you all.

## License

[Apache-2.0](../LICENSE). The packages in grapes keep the licenses their authors gave them.
