# Fleets

How many machines are run from one configuration repository: servers, appliances and
Kubernetes nodes, on rented hardware, in a datacenter or at home. It gathers what `vision.md`
(Fleets), `ideas.md` and decisions 0008, 0040, 0043, 0045 and 0047 say, plus lessons from running
a Kubernetes fleet on an immutable, API-only OS and a study of how such systems and their fleet
managers are built, into one design. Status: proposed, 2026-11-26; revised 2026-12-11 around
signed releases. The agent's side is decision 0057.

## What it has to do

- Every machine runs a signed release, which pins a reviewed commit and the system each machine
  builds to, and anyone can see which.
- A change rolls out at a pace the release sets, stops when its first machines fail, and each
  machine that breaks puts itself back.
- As much as possible applies live. Reboots are rare, planned, and never two at once where it
  would cost quorum or a replica.
- A new machine goes from blank disk to serving its role with no shell and no hand-written
  config, and its identity survives install, rollback and reinstall.
- Losing the coordinator loses history, the fleet view, and the source of machines that use only
  it. Machines keep running, booting and following releases from their other sources.
- A compromised coordinator, mesh or git host can withhold or delay releases, nothing else. It
  can't make a machine run what nobody signed, wipe it, or roll it back.
- One machine and a thousand use the same model and the same verbs. A desktop that follows its
  repository can require signed releases too.

## Principles

1. **Git holds desired state.** Roles, machines, the lock, secrets and the keys that sign
   releases are in the repository (0008). The coordinator holds only what git can't: what each
   machine runs, its facts, approvals, signatures being collected and history.
2. **Machines pull and check.** A machine checks a release's signatures, verifies the
   configuration and lock it fetches against the release's hashes, and fetches the system the
   release pins for it. It evaluates only when the release pins nothing for it, or as an auditor.
   Nothing pushes a system onto a machine except a person allowed to `push`.
3. **The plan drives everything.** Each change has a tier (live, next login, soft reboot, reboot)
   and a disruption class. Rollouts pace by both, approvals are per tier, and reboot slots exist
   only for what needs one.
4. **Live first.** The reboot tier is for what can't change under a running kernel: a new
   kernel, initrd or bootloader. Everything else restarts what changed (see Staying live).
5. **systemd does the work.** Units, restarts, `daemon-reexec`, soft reboot, boot counting,
   `boot-complete.target`, credentials, timers, transient units, the journal. wrath decides what
   changed; the agent is remote hands for the same code paths the CLI uses.
6. **Nothing at boot waits on the network.** Unlocking disks, booting and starting the system are
   local. The one exception is a role that chooses remote unlock, and its plan says so.
7. **A small core.** The core gains a few contracts (JSON plans and status, release checks,
   operations, floors). The coordinator, providers, the discovery image and clustering are
   packages and modules in grapes, built and cached like anything else.
8. **Powers that only delay can be handed out widely; powers that change what runs can't.**
   Halting a rollout or revoking a certificate is safe to delegate. Signing a release, wiping or
   rolling back needs a key a person holds.

## The nouns

| Noun | What it is | Where it lives |
|---|---|---|
| Repository | Roles, `machines.toml`, the lock, secrets, signer keys | git |
| Role | A kind of machine, built and locked once (0008) | `roles/NAME.toml` |
| Machine | A name, a role, machine values, an identity | `machines.toml`, the machine |
| Identity | The SSH host key: secrets recipient, the key other keys hang off | the machine |
| Node key | The machine's starmole key, signed by the identity at enrolment | the machine |
| Facts | Detected: SMBIOS UUID, CPU, memory, disks by path, NICs, TPM, BMC | the agent |
| Channel | A name with a sequence of signed releases: `prod`, `canary`, `test` | releases |
| Release | A step of a channel: commit, tree and lock hashes, each machine's system | sources |
| Signer | A key listed in the repository that may sign a channel's releases | git, a person |
| Source | Where a machine fetches releases, configuration and builds | `[updates] from` |
| Rollout | Machines moving to a release in their slots, braked by its canaries | the machines |
| Halt | A signed record that stops a rollout; it can only delay | any source |
| Health check | A unit a role declares; gates `boot-complete.target`, tests local function | role |
| Guard | A module's step before or after a disruptive change: drain, wait for quorum | module |
| Window | When reboot-tier changes may happen, per channel or role | repository |
| Operation | A resumable action with an id, outside generations: bootstrap etcd | the machine |
| Floor | The oldest generation a machine may go back to, after state moved forward | the machine |
| Security floor | The oldest release any machine may run, signed like a release | releases |

A channel used to be a git ref. A ref proves only that someone could push to the git host, a
machine can't check it offline, and wrath fetches commits as archives that the host could swap.
A signed release names the content itself, so a machine accepts it from any source and checks it
without trusting the path it came by.

## Pieces and how they connect

```text
   git repository ──── CI: wrath update, evaluate and build every machine, push the cache,
   (roles, lock,        make a release candidate, sign `test` itself
    signer keys)                  │                               │
        │                         ▼                               ▼
        │                 cache (bucket, 0038)         signers sign on their own devices
        │                         ▲                               │
        │ mirror                  │ fetch the pinned systems      │ signatures
  ┌─────┴────────────────┐        │                               │
  │     coordinator      │◄───────┼───────────────────────────────┘
  │ SQLite: machines,    │  wrath/agent/1                 agent ── wrath (the CLI's code)
  │ approvals, releases, │◄──── starmole ────────────►      │       systemd: units, transient
  │ heartbeats, history  │  (iroh, dials out, tags,         │       switches, health checks
  └──────┬───────────────┘   revocation)             one per machine
         │ jobs over starmole
  ┌──────┴───────┐
  │  providers   │  Hetzner Robot / Cloud, PXE, Redfish, qemu: power, next boot, rescue
  └──────────────┘
```

### On each machine: wrath and the agent

wrath is unchanged in kind: it plans, switches, rolls back and boots. What the fleet adds to the
core:

- `plan --json` and `status --json` as a versioned contract. The agent and coordinator read
  nothing else, so an older agent understands a newer system as long as the contract holds.
- Release checks in `[updates]`: signatures, serials, hashes, floors (Releases, below).
- Health checks (0045): a role lists units that must pass. They gate `boot-complete.target`, so a
  generation that boots but can't serve rolls back by boot counting. They test what the machine
  does itself; reaching the coordinator or the mesh is never one, or an outage during a rollout
  would roll back every machine that rebooted.
- Operations as records in `/wrath/operations/`, plain JSON readable with `jq` from rescue media,
  one at a time under a lock, each with an id so a retried request is a no-op.
- Module commands (0043) for operations a role brings: `wrath --host cp1 kube bootstrap`.
- Rollback floors: a module declares state that only moves forward (etcd after an upgrade, a
  Postgres major version). Past one, `rollback`, `try` and the boot menu refuse what's below it,
  and the plan says so.

The agent is `wrath agent`, started by systemd for each call the machine's starmole daemon passes
on as the service `wrath` (0047). starmole dials out, so it works behind NAT with no ports open.
Decision 0057 says what it serves and in what order it grows. In short:

- Reads: status, facts, plan, logs, kernel log, units, support bundles, and later typed status
  kinds a caller can watch, each marked by how sensitive it is.
- Two ways to change what runs. `push` sends any system and applies it, for admins. `follow`
  moves the machine to a signed release, for everyone else, the coordinator included.
- Store paths that come with a `push` are checked against their names where the name is a hash of
  the content, and build records are taken only from callers allowed to `push`.
- A switch the agent starts runs as a transient unit writing an operation record, so a switch that
  restarts starmole, the network or the agent itself finishes, and the caller reads the record
  when it reconnects.
- Module commands and operations, each its own permission.
- An admin may open a shell; servers can turn that off, and `[agent] expose` turns off the remote
  agent entirely.

### The coordinator

A small service with SQLite, also a starmole node holding an issuer certificate. It:

- tracks machines (key, role, tags, pending or accepted, the last heartbeat) from small
  heartbeats, and pulls detail from a machine only when someone looks;
- shows each rollout: which machines moved, which wait and why, plans by role for approval;
- collects signatures on release candidates and publishes releases, never signing one itself;
- can be a source: it mirrors the repository with its own token and serves configuration,
  releases and builds, so machines need no git host access and can be limited to starmole;
- mints single-use invites within the tags its issuer certificate allows, runs provider jobs and
  keeps history.

It never holds a key that signs releases, signs builds or decrypts secrets. What it does as
itself, delaying or carrying a signed request, stays safe because machines check what they're
asked to do. The service that signs machines in for certificate renewal and the disk unlock
service run elsewhere. Its database can be rebuilt from git plus heartbeats, apart from history.

Machines with `[notify] by = "coordinator"` (0045) leave notifying to it: it sends their events
from the repository's `[notify]`, batched and routed by role.

Its page is a block in the starmole console, the fleet's one view: machines and their state,
rollouts, clusters when the fleet runs Kubernetes, and what providers report. Opening a machine
goes to that machine's own agent page (`wrath-ui`, 0047): its generations, what catching up would
change, logs and actions. Those calls go straight to the machine as the viewer's machine, so each
machine still decides what a viewer may do, and the coordinator never acts for a person it was
told about.

That page is a block in the starmole console, the fleet's single view in the way Omni is for
Talos: machines and their state, rollouts, clusters when the fleet runs Kubernetes, and what
providers report. Opening a machine goes to that machine's own agent page (`wrath-ui`, 0047):
its generations, what catching up would change, later logs and actions. Those calls go straight
to the machine as the viewer's machine, so each machine still decides what a viewer may do, and
the coordinator never acts for a person it was told about. What the coordinator does as itself,
moving machines between commits, stays safe because machines check what they're moved to.

### Providers

Separate processes, each holding its own credentials: Hetzner Robot, Hetzner Cloud, PXE/iPXE,
Redfish, qemu. They power machines on and off, set the next boot (network or disk), boot rescue,
and report what the provider knows. Facts have a common shape plus what each provider adds. The
coordinator calls them as jobs; it never holds their credentials.

Each provider can be a starmole service on whatever machine holds its credentials: the PXE
provider on a machine in the rack it boots, the Hetzner one wherever its token lives. The
coordinator reaches them by name and needs `service:` caps only for those it drives, so a
provider's credentials never leave its machine. Address ranges for machines (the tun addresses
starmole certificates carry, and a provider's own networks) come the same way: the coordinator
asks a provider, then writes them into invites.

### CI

On every commit: `wrath check`, evaluate and build every machine, push to the cache with signed
traces. For a commit meant for a channel it makes a release candidate: the commit, the
configuration's tree hash, the lock's digest and each machine's system, plus the plan from the
channel's current release, per role. CI signs `test` releases itself when the repository lists
its key for `test`; other channels wait for their signers. A bot opens the `wrath update` pull
requests. CI needs no fleet access.

Who builds and who holds the cache key is the deployer's choice, and the docs describe the usual
ones: a home or small team with GitHub, CI and one cache key; a company with internal git
mirrored by the coordinator and its cache key in an HSM; and a fleet that trusts only its own
builders, accepting a trace when several of them agree.

### Caches

Buckets (0038) that machines trust by key. A fleet pulls from a cache CI has filled, so no
machine waits on a build at rollout time; `[updates] build = false` makes that a rule. Machines in
one place can fetch from a cache there, or from each other, since paths named by their content
check themselves.

## Identity

A machine's identity is an ed25519 key: its SSH host key. `wrath secret machine` makes it
before install and secrets are encrypted to it. The other keys a machine has hang off it.

When the machine joins starmole it gets a node key of its own, passed as the systemd credential
`starmole.identity` and sealed by the TPM with `LoadCredentialEncrypted` when there is one. At
enrolment the identity signs the node key, and the coordinator checks that signature against the
identity it already knows, records the binding, and can carry the identity in the certificate so
peers see it too. Keeping the two apart means:

- A leaked or lost node key is cheap to replace: a new key and certificate, the same machine, no
  secrets re-encrypted.
- The starmole daemon is the most network-facing code on the machine. A bug there can't give away
  sshd's host key or the key secrets are decrypted with.
- The host key already signs for sshd and works as an age recipient; a third protocol would add
  to that.

The rest:

- A blank-slate machine enrols with a throwaway node key before it has an identity. The
  installed system binds its real node key to the identity when it joins.
- Rollback never touches it. A reset or reprovision chooses: keep the identity (same machine,
  new disk) or start over (a new machine that enrols again).
- An invite is spent once, at the first join. Every later connection uses the certificate. A
  join with a clock that's behind keeps the certificate and uses it once NTP sets the clock.
- Revoking the certificate cuts the machine off everywhere within seconds. Today only the
  network key revokes. starmole should gain revoker certificates: signed by the network key,
  scoped by name, tag or issuer, able only to revoke, each revocation logged. The coordinator,
  an on-call person and the unlock service are the first to hold one.
- Signing a machine in for a new certificate checks a list of revoked identities kept in git, so
  a revoked node key can't sign itself back in. Certificates live as long as the sign-in service
  may be down.
- Access to secrets (a cluster's CA, disk unlock, role keys) is bound to node ids recorded in
  git, never to tags, since whoever issues tags could otherwise hand out secrets.

The user docs say all of this: what's made when, what reset and rollback keep, what to do when a
board with the TPM is replaced.

### Secrets for many machines

Encrypting every secret to every machine means re-encrypting everything when one joins. Instead
each role gets a role key, kept in the repository encrypted to the role's machines and the
admins. A role's secrets are encrypted to the role key plus the admins. Accepting a machine
re-encrypts one small file, the role key, to one more recipient. A person makes that commit with
`wrath machines accept`; CI with an admin key may do it only for `test` roles. Removing a machine
rotates the role key, which re-encrypts that role's secrets. Per-machine secrets (its own keys,
Secure Boot) stay encrypted to the machine's own key.

## Releases and following

0040 has machines follow a repository: `[updates] from`. A fleet adds a channel, the keys that
sign it and the sources it comes from:

```toml
[updates]
from = ["starmole:fleet", "github:acme/fleet"]   # tried in order
channel = "prod"
signed_by = ["sk-ssh-ed25519@openssh.com AAAA...", "ssh-ed25519 AAAA..."]
signatures = 2                                   # how many of them must sign
switch = "auto"                                  # live changes now, the rest in a window
```

Every source serves the same signed releases, so their order only decides which is asked first.
A machine with no `channel` follows its repository's newest commit as today.

### A release

```toml
version = 1
channel = "prod"
repository = "github:acme/fleet"
commit = "3f9c..."
tree = "sha256:..."          # the configuration's tree hash
lock = "sha256:..."          # the lock's digest
serial = 1042
issued = 2026-12-11T10:00:00Z

[systems]                    # by machine: machine values make each system its own
cp1 = "/wrath/store/...-system"
storage1 = "/wrath/store/...-system"

[rollout]
start = 2026-12-11T12:00:00Z
duration = "6h"
canaries = ["node:51f8a2c9e3...", "node:a1b2..."]

[[signatures]]
key = "sk-ssh-ed25519@openssh.com AAAA..."
sig = "..."
```

Signatures are SSH signatures, so a hardware key (`ed25519-sk`) signs with `ssh-keygen -Y sign`
or `wrath release sign`.

### What a machine accepts

- Signed by enough of the keys its running generation lists for the channel. Authority comes from
  the listed keys, never from a starmole tag.
- A serial newer than the last one it saw, kept outside generations. A release is never refused
  for being old, so a machine that was off for a year applies the newest one it finds.
- Not below the install image's serial, so a new machine can't be fed an ancient release, and not
  below the security floor.
- Issued no later than a trusted clock allows. A release from the future waits, neither applied
  nor refused, until the clock catches up or time sync succeeds; before sync, the install image's
  build time is the clock's floor. A stolen key can't sign a huge serial to lock every later
  release out, and a machine with a bad clock isn't stranded.
- The configuration it fetches hashes to `tree` and `lock`, from whichever source served it. Until
  a machine follows releases, following a GitHub ref trusts GitHub with the archive it serves,
  which is no more than trusting it to move the ref.
- The system it fetches is the one pinned for it. A machine with no pinned system, or a role
  marked as an auditor, evaluates the configuration; an auditor that arrives somewhere else than
  the release says signs a halt.
- A warning when no new release has been seen for a while catches a source that withholds.

Signer keys change through releases: a release signed by today's keys can list new ones for the
next. Keys a machine has seen retired are kept outside generations, so a rollback can't bring one
back. Splitting the keys that move a channel from one held offline that may replace them is open.

### With a coordinator, and without

Releases need no coordinator: a machine finds them in any source and paces itself. The
coordinator adds a source, the fleet view and approvals. If it's gone, machines that list another
source keep following; those that list only it keep running what they run.

## Flows

### Enrolling a machine

1. A provider boots the discovery image on the machine: a UKI from a USB stick, PXE, a cloud
   snapshot or rescue-and-dd. The image holds no secret, only the network's id. A single-use,
   short-lived invite arrives on the kernel command line, in a small config partition of plain
   JSON files or in cloud metadata. It brings up DHCPv4, SLAAC and DHCPv6.
2. The discovery system makes the machine's key (TPM-sealed when there is one), joins starmole
   as `tag:pending` and reports facts. No rule matches `tag:pending`, so it can reach nothing. A
   reported TPM endorsement key proves nothing until it passes credential activation.
3. Match rules in the repository pick role and placement from the facts: `role = "storage"`
   when there are two NVMe disks; datacenter, zone and rack from the provider. Disks are named
   by path from the facts, never picked by order.
4. A person accepts with `wrath machines accept NAME`, which fetches the facts and key, writes
   `machines/NAME.toml`, re-encrypts the role key and opens a pull request. Policy may accept on
   its own only into roles that hold no secrets.
5. The coordinator retags the machine with its role's tag. The agent installs the newest release
   for the machine, carrying the identity onto the disk.
6. The machine reboots into its role. Once its health checks pass, it's accepted.

Cloned disks: a TPM-sealed node key doesn't survive cloning. Without a TPM, changed DMI or disk
serials make the machine a new, pending one.

### Rolling out a change

1. A pull request merges. CI builds every machine, pushes to the cache and makes a release
   candidate with its plans.
2. Signers review the candidate (in the coordinator's page, or with `wrath release` from a
   checkout, which shows the whole diff since the last release with changes to secrets, signer
   keys, caches and `[agent] allow` flagged) and sign it on their own devices. The release is
   published to the sources.
3. Each machine sees the release and works out its slot from a hash of its node id and the
   release, spread over the rollout's duration. The canaries' slots come first.
4. Past the canaries' slot, a machine asks the canaries the release names, over starmole, and
   moves only once enough of them report the release healthy for long enough. Stopping needs
   several failures, so one bad node can't freeze every rollout.
5. In its slot the machine fetches the release, checks it and applies:
   - Live and next-login changes switch now.
   - Soft-reboot and reboot changes are staged with `--boot` and wait for a window. Guards run
     first (drain the node, wait for etcd quorum). Machines sharing a quorum take a lease from
     what the quorum protects: an etcd lock or a Kubernetes Lease through the module's guard, or
     a small lock service any machine can run for groups with no lock of their own.
   - A change that touches the agent, starmole or networking is applied as a `try`, kept once the
     machine's starmole daemon reaches the network again, or a person confirms.
6. Health checks pass, the machine reports, and later slots see it among the healthy.

The decision is a pure function of the release, the machine's state and what it heard, and its
inputs and result are in `status --json`: "waiting: slot at 14:10, 2 of 3 canaries healthy".

A signed halt stops a rollout wherever it's found. It can only delay, so halt keys can be handed
out widely: to on-call people, auditors and monitoring. A signed resume lifts it.

What needs a person is set per channel and per tier. Approvals are per role and release, with a
ceiling: "live changes, restarting these units". A machine whose own plan goes past it (a reboot
nobody approved, a floor, an operation, drift from what it was told) waits for a person. `test`
applies everything on its own; `prod` applies live changes on its own and waits for approval
before soft reboot, reboot or any change to disks.

A module marks the units that hold quorum or serve traffic. A live change that restarts one is
paced like a reboot, and a role can set how many restarted units send a live change to a window.
The plan says "restarts 140 units" as plainly as "needs a reboot".

A Kubernetes version change isn't spread over slots: its cluster command sequences it.

### Going back

The usual way back is a release of a revert. In an emergency a person signs a rollback naming
machines by node id and the release's serial; the coordinator can carry it but not make it.
Machines past a floor or the security floor refuse and say why. Recovery stops instead of
looping: a failed trial boot falls back once, and a bad fallback waits for a person.

An admin with an uncommitted fix runs `wrath try --host cp1 --for 30m`. The machine stops
following while the try runs, warns before it ends and accepts an extension; a release that
contains the change, or an explicit override, supersedes it. `wrath keep --host cp1` turns the
admin's source change into a commit or a pull request, since a built system can't be turned back
into TOML.

### Operations

Some changes aren't a new generation: bootstrapping etcd, a Kubernetes minor upgrade, replacing
a disk, reprovisioning. The plan has two more outcomes beside the tiers, "needs an operation"
and "refused", and apply does nothing for those. Operations are module commands run through the
agent, one at a time per machine under a lock, each with an id, recorded as JSON and resumed by
running them again. A cluster command on an operator's machine sequences them across machines
with the same leases and guards as reboots.

Reprovisioning is a wipe and reinstall, below.

### Wiping and reinstalling

An installed machine keeps the discovery system on a small base partition, as one more boot
loader entry beside its generations. The data disks are separate and encrypted. Base needs no
secret of its own and is updated like any generation, so it doesn't fall behind on kernels.

1. The agent's `wipe` verb boots base once (`systemctl reboot --boot-loader-entry=base`). If
   base fails to come up, the next boot is the current generation again, so a bad wipe doesn't
   leave the machine unreachable.
2. Base runs `cryptsetup erase` on the data disks, which destroys their keyslots, and
   `blkdiscard` when asked for clean disks. It doesn't partition anything: the role's install
   does, so a reinstall and a first install take the same path.
3. Base joins as `tag:pending` with a new key and answers `facts`, as in enrolment.

The wipe ends the install's identity, the starmole key, with its certificate and tags, since
those shouldn't outlive the data. The hardware's identity survives: the TPM's endorsement key,
or the DMI serial without a TPM. Asking to reinstall a machine makes the coordinator expect that
endorsement key back. When base reports it and passes credential activation, a role that holds
no secrets is accepted without a person and enrolment runs from step 5; anything else waits for
approval. The endorsement key survives a TPM clear, so it names the hardware, not its owner.
Without a TPM, the agent writes a single-use invite to the base partition before the reboot;
that is weaker, since anyone reading the disk in that window could take the place, and fine for
a lab.

Decommissioning is a wipe nothing expects back: the certificate is revoked, the coordinator drops
the record, and base clears the TPM (through the firmware's physical presence request when it
must) and powers off.

`wipe` needs a person's signed request naming the machine's node id and serial, so neither a
compromised coordinator nor a wrong host name can wipe a machine. A machine whose disk fails
loses base with it, and that one case goes back to a USB stick or the network.

A desktop or laptop has no rule allowing `wipe`, so nothing can wipe it from the network. Base is
still useful there: its boot menu entry reinstalls the machine without a USB stick, asking at the
console before it erases anything.

### Unlocking disks

Each encrypted volume lists the ways it unlocks, tried in order:

```toml
[disks.encryption]
volumes = ["state", "var"]
unlock = ["tpm", "remote", "ssh"]

[disks.encryption.remote]
service = "unlock"
```

TPM unlock with a signed PCR policy and SSH unlock in the initrd are built. Remote unlock asks a
service over starmole for a key: a stolen server has to ask, the service refuses once the
machine is disabled there, and an imaged disk carries the same identity and is refused too. The
service:

- seals a fresh key on every boot and forgets the previous one, so a disk that left without its
  server (RMA, a swapped mirror, decommissioning) carries a stale blob;
- refuses to unlock a machine that is online and unlocked already, and reports every unlock;
- keeps its own deny list, which takes effect at once;
- checks the node key against the revoked identities, not the certificate's expiry, so a server
  that was off longer than its certificate lives still unlocks;
- runs apart from the machines it unlocks, so a cold start can't deadlock, and apart from the
  coordinator, since its keys open any stolen disk.

Remote unlock makes boot wait on the network, so a role chooses it and its plan says so. Unlocking
with keys split among peers isn't offered: after a power cut every peer is locked, and enough
compromised peers hold every key.

Every unified kernel image ever signed for a role satisfies a signed PCR policy, so an old,
vulnerable one still unlocks. A version floor, through `systemd-pcrlock` or a TPM counter, closes
that.

### Debugging

The agent serves the journal, the kernel log, unit status, support bundles and file reads, so
diagnosing a machine needs no new tool per failure. `wrath shell PKG` brings tools the
generation lacks, without changing it. A shell over starmole is there for the admin tag and off
for others; servers can turn it off entirely. A second way in (management network, console,
BMC) stays possible, and the VM harness reaches a machine over vsock when its network is down.

## What git owns, and what the API does

| Kind | Examples | In git? |
|---|---|---|
| Reads | status, logs, facts, plans | Nothing changes |
| Actions | reboot, drain, bootstrap etcd, snapshot, wipe | Operations with ids, recorded |
| Moving between known states | follow a release, rollback, `try --for` | The target is in git |
| Runtime state | etcd membership, issued certificates, the node's address | Owned by reconcilers |
| Intent | add a package, change the Kubernetes version, open a port | Yes, and only there |

A value belongs in git if reinstalling the machine from git needs it: the Kubernetes version and
CIDRs do; an etcd member id, cordon state and today's certificate don't.

`wrath add`, and `wrath set` for option values, write wherever the configuration is (`cli.md`,
Where a command acts):

| Context | Writes to | Then |
|---|---|---|
| A desktop or standalone server | `/etc/wrath` or the directory | Applies |
| A checkout of a fleet repository | The checkout | You commit, push or open a pull request |
| The coordinator, later | The repository, as a pull request | A release moves machines |
| A machine following releases | Nothing | Refuses, naming the file |

No machine pushes to git or holds write access, and twenty identical machines are one edit to
their role. `wrath set` edits where `wrath why` says a value is set and refuses values a module
computes, keeping comments and layout. Edits from the coordinator come later and only as pull
requests: someone who can't read an age secret can still overwrite it, and a commit's author is
only text.

## Modules as plugins

Anything known when the configuration is evaluated goes in the generation. What can't be known
then (which node bootstraps etcd and whether it has, current membership, the address chosen,
rotating certificates, join tokens) goes in small reconcilers: ordinary services a module ships,
idempotent, writing their status where the agent serves it. No controller runtime in the core.

A module is already a plugin: it renders units and packages, adds commands with closed sets of
programs (0043) and is pinned in the lock. Enabling one is configuration. What it still needs:

- Module commands served by the agent, each its own permission.
- Status kinds: JSON files under `/run/wrath/status/KIND/`, one directory per unit that owns it,
  served by the agent and watchable. A kind is sensitive by default unless the module says
  otherwise, and a sensitive kind needs its own grant.
- Guards and disruption classes, which rollouts need anyway.
- Cluster commands, run on an operator's machine: `wrath kube upgrade prod` evaluates the fleet
  repository and runs the command declared by the module version its lock pins, so the client and
  the machines never disagree on versions. A command fans out with `--host role:prod-cp`. The
  coordinator can run the same commands as jobs.

Plugins are programs speaking JSON lines; no loaded libraries or WASM. A community module is root
code, trusted as any module: pinned, reviewed, never fetched while running. The core sandboxes
reconcilers and owns their status directories. The interface stays unstable until two clustering
modules use it.

## Staying live

The tiers decide how often a fleet reboots. To keep the reboot tier small:

- New packages, services, extensions and drivers are new store paths and started units: live.
- A kernel module built for the running kernel loads now. Kernel modules are packages built
  against the kernel, and a module that declares one has it loaded; only one built for a new
  kernel waits.
- Patches to userspace, libc and systemd included, restart the units whose closures reference
  what changed; systemd itself gets `daemon-reexec`. Soft reboot only when restarting everything
  is the honest answer.
- Runtime configuration (a container runtime's config, a service's options) restarts the
  service. No config needs a reboot just to be read.
- The plan says per change why it isn't live, so an unexpected reboot has a reason a person can
  read and a module author can fix.
- Reboot-tier changes wait as pending for a window; status shows when the running kernel and the
  booted-next one differ. Kernel live patches may later cover security fixes within one version.

## Refused by design

What the earlier fleet and others taught, as rules:

- A change that formats or retargets a disk is never applied from a diff. The plan refuses it,
  or it's an operation someone runs. Leaving a setting out never means "wipe".
- A generation records its whole system, so reinstalling or rolling back can't silently lose a
  kernel module or an image choice.
- Kernel options and hardening defaults (seccomp, user namespaces, nftables or iptables) are
  configuration, shown in the plan, chosen per platform or role.
- Merging configuration never appends duplicates to a list, and modules expose what needs
  changing as options, so no raw patch language creeps in.
- Services that hold quorum restart one machine at a time: a hostname change never restarts
  etcd on every control plane at once.
- Retries are harmless: an operation with an id that already ran answers with its record.
- No mode-dependent identities, no undocumented token behaviour, no metadata that survives a
  reset by surprise. The lifecycle is written down.
- Never a management API or installer unauthenticated by default, nor security that can only be
  chosen before install.
- No service holds a key that signs releases, signs builds or decrypts secrets, and no machine
  commits only once a server answers.
- Signed records don't expire, so a machine that was offline is never stranded by its own
  metadata.
- Status spreads between machines rate-limited and as status only, never as configuration.

## Commands

Existing verbs, with targets, before any new command:

| Command | With a fleet |
|---|---|
| `wrath status --host SEL` | What each machine runs, its release, pending reboots, why it waits |
| `wrath plan --host SEL` | Plans per role for the selection, with the machines each covers |
| `wrath apply --host SEL` | From a checkout: push to the selection now, if allowed to `push` |
| `wrath release --channel prod [COMMIT]` | Make a release candidate and show what it changes |
| `wrath release sign` | Sign a candidate with your key |
| `wrath halt prod` | Sign a halt for the channel's rollout; `--resume` lifts it |
| `wrath rollback --host SEL` | Sign a rollback for the selection, carried to it |
| `wrath set OPTION VALUE` | Write an option's value where the configuration is |
| `wrath --host SEL CMD` | A module command or operation on the selection |

`SEL` is a machine name, `role:NAME`, `channel:NAME`, a tag or `all`. Going through the agent
when there's starmole, and SSH otherwise. `wrath machines` lists pending machines, accepts,
rejects or resets them. `release` and `halt` are new because no verb signs anything today; the
rest are targets on verbs that exist.

## What a role configures

Nothing fleet-specific: a server's kernel, networks, firewall, access, storage, time and
updates are ordinary options (0046), shared through roles and profiles. What differs per machine
(addresses, gateways, rack, management address) is a machine value, allocated at enrolment and
pinned in the lock. Facts gain NICs by driver and PCI path, disks by path and the BMC model, so
match rules can pick a role from hardware and a role can match ports without naming them. BIOS
settings are applied through the BMC by a module command, with the same guards and windows as a
kernel update.

## Kubernetes nodes

A product on top, with nothing in the core that knows Kubernetes: a `kube` platform with no
shell, PAM, getty or sudo (0030), `systemd-oomd` off and a kernel with what the CNI needs;
containerd, runc or crun, CNI plugins, etcd and Kubernetes, first from upstream release binaries
pinned by hash, then from source; drbd and zfs as ordinary packages. A cluster is a file:

```toml
# clusters/prod.toml
[cluster]
kind = "kubernetes"
version = "1.35"
control_planes = "tag:prod-cp"
workers = "tag:prod-worker"
bootstrap = "cp1"            # named, never elected
pod_cidr = "10.244.0.0/16"
cni = "cilium"
```

`wrath kube init prod` makes the cluster's CAs and keys as role secrets. A `kube-node` reconciler
picks the node's address, issues control-plane certificates, joins etcd as a learner and promotes
it, and runs a local load balancer for the API so no shared address is needed. Bootstrap is an
operation on the named node, since electing one risks two etcd clusters. The API server is a
starmole service: kubectl goes through a proxy that reads starmole's identity line and passes the
user and groups on as impersonation, so revoking someone in starmole cuts them off at once.
Nothing maps to `system:masters`.

The version in `clusters/prod.toml` is intent, released like any setting; `wrath kube upgrade
prod` applies it in order: control planes one at a time, then workers, with guards draining
through the Kubernetes API. Prove the module interfaces on a standalone etcd or Garage module as
well, since etcd is half of the Kubernetes one.

## In the core, and outside it

Core: the JSON contracts, release checks (signatures, serials, hashes, floors, slots, the canary
brake, halts), health checks, operations, floors, the two extra plan outcomes, the agent's split
between `push` and `follow` and its transient switches, module commands and status kinds in the
agent, selectors for `--host`, `wrath release`, `wrath halt` and `wrath set`. Several thousand
lines, which the core's budget has to make room for.

Outside, as packages and modules in grapes or their own repositories: the coordinator,
providers, the discovery role and image, match rules, the unlock service, a small lock service,
reconcilers and the Kubernetes modules.

## Order

Two tracks. Machines you don't own yourself stay off the fleet layer until trust steps 0 and 2
are done. A harness with several VMs on one starmole network comes first, and every fleet
behaviour gets a scenario.

Trust, in order:

0. Close the agent's holes: `receive` checks paths named by their content and takes build records
   only from callers allowed to `push`; `push` and `follow` split; switches as transient units
   with operation records; the multi-VM harness. Done when a caller without `push` can't plant a
   path or record a later build uses, and a switch that restarts starmole leaves a record the
   caller reads on reconnect.
1. A thin machine API (0057): versioned `status --json`, `plan --json` and `wrath/agent/1`; logs,
   kernel log, units, support bundles; `[agent] expose`; module commands. Done when a broken VM is
   diagnosed to the failing unit with agent verbs only.
2. Signed releases: the record and the rules above, `from` as a list, `wrath release` and `wrath
   release sign`. Done when a VM follows a signed release from a `path:` repository; forged,
   older, mismatched and far-future releases are refused or wait; a machine that was off past
   everything applies the newest release when it wakes. A desktop that follows its repository
   can require signed releases as soon as this works.
3. Self-paced rollouts: slots, the canary brake, halts, the decision in status, disruption
   classes, quorum leases, windows. Done when, with five VMs, a bad release stops at the canaries,
   a halt stops a good one partway, and at most one quorum member restarts at a time.
4. Enrolling real hardware by hand: the discovery image and config partition, Hetzner by hand,
   `wrath machines accept`, TPM or SSH unlock. Done when a blank Hetzner server serves its role
   after one accepted pull request.

Product, beside it on a lab from step 1: a Kubernetes module set on the thin API with its
interfaces marked unstable, upstream binaries first, module commands and status kinds as files,
then a second clustering module before the interface is called stable.

After both: the coordinator (source, mirror, approvals by role, signature collection,
heartbeats, history); the remote unlock service; revoker certificates in starmole; match rules
and a provider for enrolling on its own; the Kubernetes modules hardened (the identity proxy,
guards, upgrades); pull requests from the coordinator; integrity (a read-only store, fs-verity,
role UKIs signed by CI with a version floor, attestation, traces several builders agree on).

Experiments to run early: evaluation time on a server with an empty store, and the time when the
release pins the system; closure size and transfer time for a small server role over a relayed
connection; restarting starmole and networkd during an agent call; which Hetzner dedicated
models have a usable TPM; whether `fixate-volume-key=` hashes can come from a TPM-sealed
credential in the initrd, so CI can sign one UKI per role.

## Open

- Splitting starmole's network key, and who revokes until revoker certificates exist.
- Where release candidates are published, and the record's exact format.
- Which machines audit, and whether a role may require evaluating on the machine.
- Splitting the keys that move a channel from one held offline that may replace them.
- Boot packages are trusted by the cache's signature alone until several builders agree on them.
- The plan JSON's stability promise, and how long old discovery images are supported.
- The new generation preparing its own boot: a small sandboxed program shipped by the new system,
  so an old agent never has to understand a new system's boot.
- Secure Boot for a fleet: CI signs one UKI per role, with per-machine data moved to a
  TPM-sealed credential on the ESP, if `fixate-volume-key=` can read it there.
- Invites over plain PXE can be read on the wire; iPXE over HTTPS or a TPM quote checked at the
  exchange stops that.
- Multi-repository fleets (a platform team's base plus product repositories).
