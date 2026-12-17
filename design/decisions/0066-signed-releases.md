# 0066: Signed releases

Status: accepted, 2026-12-16.

## Context

A machine that follows a repository (0040) fetches its newest commit and applies it. That
trusts whoever can move the ref, and the host for the archive it serves: wrath hashes the tree
it unpacks, but checks it against nothing. A machine with a bad clock, one that was off for a
year, and a machine being fed an old commit all behave the same, since nothing remembers what a
machine has seen.

design/fleet.md replaces the ref with signed releases: a record that pins a commit, the tree and
the lock, and the system each machine runs, signed by keys the configuration lists. It's step 2
of fleet.md's order, after the agent's (0057), and before rollouts, which pace and brake what a
release starts. This decision is the part a single machine needs: the record, what a machine
accepts, where releases are kept, and the commands that make and check them. Pacing, canaries,
halts and approvals stay with step 3.

fleet.md had channels, named series of releases such as `test` and `prod`. This decision has
one series per repository, and stages it with signatures instead (below), so there's one
concept less.

Today, cache keys are ed25519 in wrath's own format and nothing on a machine verifies an SSH
signature. People sign with SSH keys they already have, often on a hardware key.

## Decision

### Following releases

```toml
[updates]
from = "github:acme/fleet//servers"
signed_by = [
  "sk-ssh-ed25519@openssh.com AAAA... alice",
  "ssh-ed25519 AAAA... ci",
]
signatures = 2
```

A machine whose configuration lists `signed_by` follows the repository's releases and nothing
else. Without it, it follows the newest commit of `from`, as today. `signatures` defaults to 1,
and is an error when it's more than `signed_by` has.

### Staging with signatures

`signed_by` and `signatures` are options like any other, so roles set them differently:

```toml
# roles/test.toml: anything CI releases
[updates]
signed_by = ["ssh-ed25519 AAAA... ci"]

# roles/prod.toml: what CI released and a person signed too
[updates]
signed_by = ["ssh-ed25519 AAAA... ci", "sk-ssh-ed25519@openssh.com AAAA... alice"]
signatures = 2
```

CI makes release 1042 and signs it; test machines take it. Once Alice has looked at what test
did with it and adds her signature, prod machines take it. A release she never signs, prod
skips: each machine applies the newest release that passes for it.

### A release

```toml
format = 1
serial = 1042
issued = 2026-12-16T10:00:00Z
repository = "github:acme/fleet"
commit = "3f9c..."
tree = "sha256-..."
lock = "sha256-..."

[systems.cp1]
configuration = "servers"
system = "/wrath/store/...-system"

[systems.storage1]
configuration = "servers"
system = "/wrath/store/...-system"
```

There's one `[systems.NAME]` for each machine the release covers, named as `machines.toml`
names it, or by its hostname when its configuration has no roles. `tree` is the hash wrath
already gives an unpacked tree, so a machine checks the archive it fetched against the release
without trusting the host that served it.

Signatures are SSH signatures (`ssh-keygen -Y sign`) in the namespace `wrath-release`, over the
record's bytes. They sit beside it in `SERIAL.toml.sig`, one armored signature after another, so
adding one never changes what was signed. wrath verifies `ssh-ed25519` and
`sk-ssh-ed25519@openssh.com` signatures itself with the ed25519 code it already has, requiring
user presence for a hardware key. Other key types are an error where `signed_by` lists them.

### Where releases are kept

On a branch of the repository machines follow, `wrath-releases`, as `SERIAL.toml` and
`SERIAL.toml.sig`. A machine fetches the branch the way it fetches the configuration, with the same
token, so releases are exactly as private as the repository, and nothing new needs credentials.
`updates.releases` names another place for them, such as a `path:` directory for tests and
machines without a network. starmole and a coordinator can serve the same files later.

The host can't forge a release, only withhold one. A machine warns when it has seen no new
release for `updates.release_warn` (default 30 days).

### What a machine accepts

It goes through the releases newer than the one it has accepted, newest first, and takes the
first that passes all of these. Each refusal has its own message in `status` and the upgrade's
outcome.

1. At least `signatures` valid signatures by distinct keys its running generation lists.
   Authority comes from the configuration the machine runs, never from where the release came
   from.
2. A serial newer than the newest it has accepted. The same serial with other bytes than it
   accepted is refused and kept as evidence, since a signer signed two things under one number.
   A release is never refused for being old otherwise: a machine that was off for a year
   applies the newest one it finds.
3. `issued` no later than the clock, with five minutes of slack. A release from the future
   waits, neither applied nor refused. The clock counts as wrong while it's earlier than the
   `issued` of the release the machine runs, and then everything waits for time sync. So a
   stolen key can't sign a far-future release to lock later ones out, and a machine with a bad
   clock isn't stranded.
4. The release pins a system for this machine. One that doesn't is refused, naming the machine,
   until a role can be marked to evaluate for itself.
5. The configuration it fetches for `commit` hashes to `tree`, and its lock to `lock`. The
   machine records that as where its generation came from, and `plan` and `status` show the
   release with it.

Then it fetches the pinned system from its caches and applies it as `switch` says, with the
same guards, holds and `build = false` rule as today. A release whose system would have to be
built waits.

What the machine has accepted is kept outside generations in `/wrath/system/release.json`: the
newest serial, its `issued` and the record's hash, and the signer keys a release has retired. A
key that a release removes from `signed_by` is never trusted again on that machine, even after
a rollback to a generation that lists it. A rollback on the machine is still allowed; the next
release moves it forward again.

### Signer keys change through releases

A release is checked against the keys the machine runs now. A release signed by today's keys
can carry a configuration with new ones, which then sign the next release. Losing enough keys
to sign means visiting machines with `push`, which the docs say plainly.

### Install

A machine installed from a release starts with its serial, `issued` and hash in
`release.json`, so it can't be fed anything older than what it was installed with. `wrath
install --release` takes the newest release that passes for the machine, as it would itself.

### Commands

- `wrath release make URL... --into DIR` evaluates and builds every machine of each
  configuration, fetching the configurations as a machine would, so `tree` is what machines
  will compute. All URLs must be at the same commit. It writes `SERIAL.toml` into `DIR`, a
  checkout of the releases branch, one past the newest there, and shows what changed since
  that release: per machine, its plan, with every change to `signed_by`, caches, secrets'
  recipients and `agent.allow` called out.
- Signing is `ssh-keygen -Y sign -n wrath-release -f KEY DIR/1042.toml`, on the signer's own
  device, appending to `1042.toml.sig`. wrath adds no command for it.
- `wrath release check DIR/1042.toml` verifies the signatures and says, per machine, whether it
  would take the release or how many more signatures it needs, and whether the caches that
  machine trusts have its system.
- Publishing is committing and pushing the branch, as any change. wrath doesn't write to git.
- `wrath status` shows the serial running, and the newest seen or waiting, with why.

The agent's `follow` (0057) needs no change: it runs what the timer runs, which now follows
releases.

## In the core, and outside it

Core, about 900 lines: SSH signature verification (150), the record and its checks (300),
following releases and `release.json` (250), `release make`, `check` and status (200). Signing
stays with `ssh-keygen` and publishing with git. Following a commit stays for machines that
list no `signed_by`.

grapes: `updates.signed_by`, `updates.signatures`, `updates.releases` and
`updates.release_warn` in the `updates` module, with their errors at the TOML line.

## Order

1. Verifying SSH signatures, unit tested against signatures `ssh-keygen` made, a hardware key's
   among them, and refusals: wrong namespace, wrong key, no user presence, changed bytes.
2. The record and the acceptance rules as a pure function of the releases, `release.json`, the
   clock and the running configuration, with every outcome tested, staging by signatures
   included.
3. Following releases from a `path:` directory and a repository's branch. `native-release`: a
   VM follows a signed release; forged, older, same-serial-other-bytes, mismatched-tree and
   far-future releases are refused or wait; a release with too few signatures is skipped for a
   later one; a machine that was off past three releases applies the newest.
4. `release make` and `check`, and the docs.
5. Install from a release.

## Rejected

- Channels, named series of releases. Signature thresholds per role stage one series, and a
  name nobody needs is one more thing to learn.
- Publishing releases to a cache bucket. A private fleet would need a bucket and credentials of
  its own; the repository already has both access and privacy.
- A signed git tag or commit. A machine would need git and the whole history to check one, and
  it would still pin no system.
- Signing with wrath's own key format, as caches do. People already have SSH keys, hardware ones
  included, and every signer would need another tool.
- Signatures inside the record. Signing would change the bytes the next signer signs.
- A release per machine. One record per commit is what people review and sign.

## Open

- Whether a cache's signature on the pinned system's paths is enough. A release binds names; a
  stolen cache key could still serve other content under a pinned name, until systems are named
  by their content or the release carries a digest of each closure.
- A security floor: a signed record of the oldest serial any machine may run.
- Roles that evaluate for themselves, and auditors (fleet.md).
- Splitting the keys that sign releases from one held offline that may replace them.
- Pruning old releases from the branch.

## Built so far

- Steps 1 to 4, 2026-12-17. Signatures sit in `SERIAL.toml.sig`, the name `ssh-keygen -Y sign`
  gives, and more signers append theirs with `ssh-keygen -Y sign ... < 1042.toml >>
  1042.toml.sig`.
- The record has no `lock`: `tree` hashes the whole repository, every lock in it included.
- A machine evaluates the release's configuration, at the commit and checked against `tree`, and
  refuses what it builds when that isn't the system the release pins for it. So it goes through
  the same plan, guards and holds as any upgrade, and a system that differs is caught where it's
  built. Fetching the pinned system without evaluating waits for roles that evaluate for
  themselves.
- `release make` takes the configuration from `-C URL`, so `tree` is what machines compute, and
  names machines by `machines.toml`, or by `system.hostname` without roles. A configuration with
  roles and no `machines.toml` can't be released yet. Run once per configuration, it adds
  machines to the newest release while nobody has signed it and its commit is the same.
- `release check` reads the keys from the system the release before pinned for each machine, or
  this release's, when they're in the store. It doesn't ask caches whether they have the
  systems yet.
- A plain `wrath plan` or `apply` on a machine that follows releases acts on the newest release
  it takes, or the one it took last when nothing newer passes.
- `native-release` checks it in a VM: an unsigned release passed over; signed, taken; a key not
  listed, a repository changed since the release, a release from the future and another record
  under a taken serial refused or waiting; three releases while it was off, straight to the
  newest.
- Fixed after a review, the same night:
  - A wrath that hands a command over to the one the lock pins passes it the chosen release
    and its configuration. It never fetches by itself, and one that knows nothing of releases
    stops instead of following the newest commit.
  - A record under a serial the machine took counts as evidence only when enough trusted keys
    signed it. Only `1042.toml` names a release, so no two files claim one serial, and records
    and signatures over 1 MiB aren't read.
  - The warning about no new releases goes by the release the machine took, not by records
    nobody signed.
  - An unreadable `release.json` stops following, since going on would take any older
    release.
  - A rollback to a configuration that needs more signatures than the keys still trusted holds,
    saying so at login; `wrath apply` takes the release the machine took last.
  - A record whose `tree` isn't a tree's hash, or whose configuration is outside the
    repository, is refused.
- Step 5: `wrath install --release` takes the newest release that passes, checked against the
  keys in `--signed-by FILE` or the installer's own `updates.signed_by`, never the
  repository's, and starts the machine with it in `release.json`. `--releases URL` says where
  releases are when the installer can't tell. `native-installer-release` checks it, reading
  `release.json` off the opened disk, since a test generation isn't the system a release pins.
  A machine that starts following releases through a plain `apply` still has no floor before
  the first release it takes.
