# 0054: Kernel lockdown and signed modules

Status: proposed, 2026-12-06.

## Context

The kernel recipe now takes the hardening that costs nothing a person would notice: Landlock and
Yama, hardened usercopy, fortified string functions, zeroed allocations, randomized slabs and
stacks, no kexec, no `/proc/kcore`, restricted dmesg and kernel pointers. What's left are the two
that stop root from changing the running kernel: lockdown, and refusing modules nobody signed.
Without them root can load any module, write kernel memory through `/dev/mem` or BPF, and hibernate
into an image it altered, so Secure Boot and the TPM vouch only for how the machine started.

Both have costs. Lockdown in integrity mode turns off hibernation, `/dev/mem`, `iopl`, unsigned
kexec and some debugging, and makes module signatures mandatory. Signing breaks what builds
reproduce: the kernel's build makes a fresh key each time, signs every module with it and throws it
away, so no two builds of the same kernel are the same.

Others: most distributions sign with a key their build service keeps and the kernel trusts; the
packages are reproducible only after the signatures are taken out again. Debian builds the kernel
unsigned, and a separate package adds signatures made with a key kept offline. Distributions built
from one hash per path leave modules unsigned, and lockdown off, by default.

## Decision

### Lockdown follows Secure Boot

A system with `boot.secure_boot = true` boots with `lockdown=integrity`. Without Secure Boot it
would protect nothing an attacker at the console couldn't undo, so it stays off. The plan says the
kernel's command line changes, at the reboot tier. `kernel.lockdown = "off"` is there for the
machine that needs hibernation or `/dev/mem`, and says why in the option's docs.

### Modules are signed after they're built

The kernel builds as it does now, unsigned, and its build is the one that reproduces. A second
build, `linux-signed`, takes it and signs each module and the image with the set's kernel key. Its
output is a store path like any other, fetched from the cache, and `wrath dev repro` checks it by
taking the signatures out and comparing what's left with the unsigned kernel.

The kernel trusts the key because its certificate is built in, from
`CONFIG_SYSTEM_TRUSTED_KEYS`. The certificate is public and pinned in the set beside the seed, so
it's an input like any other, and changing it rebuilds the kernel. The private key never enters a
build: the set's CI signs, and anyone building without it gets the unsigned kernel, which boots
with `module.sig_enforce` off and lockdown off, and the plan says so.

A machine that wants its own key instead, such as one built entirely by its owner, names it
(`kernel.signing_key`, an age-encrypted file like the Secure Boot keys) and builds `linux-signed`
itself.

### What it lets go of

Hibernation on machines with Secure Boot, unless they turn lockdown off. Modules from outside the
set, which have to be signed with the same key and so belong in the set. A kernel nobody signed
can't enforce signatures, so building everything from source gives a machine without that check
unless it brings a key.

## Open

- Whether the kernel's hash list for modules, proposed upstream for reproducible distributions,
  lands. With it the kernel carries the hash of every module it was built with and needs no key
  at all, which would replace `linux-signed`.
- Who holds the set's kernel key, and how it's rotated. The public cache plan answers this for
  the cache's key; the kernel key should follow the same path.
