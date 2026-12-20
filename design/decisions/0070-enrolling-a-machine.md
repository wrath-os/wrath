# 0070: Enrolling a machine: pending, accepted, one key per name

Status: accepted, 2026-12-20. Amended the same day: the installed system gets its certificate by
joining with an invite for its name, made with `--replace` and placed by install, so the issuer
keeps the record it renews from and replaces the old key itself.

## Context

A lab of three machines went from blank disks to a Kubernetes cluster with every step through
the agent over starmole, except three:

1. A booted installer has a starmole key and no certificate, so nothing lets it in. Each one got
   a single-use invite over SSH.
2. The agent can't install. Installing was `starmole exec` running `wrath install`, with the
   configuration and the passphrase for the machine's keys copied onto the stick first.
3. The installed system made a new starmole key with no certificate, so every machine fell off
   the network at its first boot and was invited again over SSH.

`fleet.md` already has the design these belong to: a machine's identity (its SSH host key) apart
from its node key (its starmole key), blank machines joining as `tag:pending`, `wrath machines
accept`, a base partition to wipe and reinstall from, and the coordinator recognising a machine
that comes back. None of it is built. This is the first slice of it, one that works with an
operator's machine and no coordinator, and it settles three things `fleet.md` leaves open: where a
blank machine's way in comes from, how a name stays on one key, and how old keys go away.

## Decision

### What stays and what's new

| Key | Lifetime | Where it comes from |
|---|---|---|
| Identity: the SSH host key | The machine's, across reinstalls and new disks | `wrath secret machine`, encrypted in the repository; install places it |
| Node key of an installed system | One install | Made on the target disk during install, sealed by the TPM when there is one |
| Node key of the installer | One boot | Made in `/run` when the installer starts |
| Name | The machine's | Its entry in `machines.toml` |

Secrets stay encrypted to the identity, so a reinstall never re-encrypts them. The node key ends
with the install, as `fleet.md` wants for a wipe: the network's view of a machine shouldn't
outlive its data. The installer keeps nothing secret, and a stick moved to another machine is a
new, pending machine there.

### A way in for blank machines

starmole gains enrolment invites: an invite that can be used many times, until it expires or
reaches its count, and that only ever gives names `pending-*`, whatever name the machine asks
for, with the tag `pending`, no user and no groups, and certificates that last a day. Today's
invites already fix the tags, groups and lifetime when they're made; the count and the naming are
new. The operator makes one:

```sh
wrath machines invite --expires 7d --count 50 > enrol.txt
```

It travels with the boot, never in the image: on the kernel command line
(`starmole.invite=...`), in a small configuration partition on a stick, or from the network-boot
service, which hands out the network id and the invite with the image. The network-boot service
stays outside wrath; the docs say what it serves. Anyone who copies the invite can add pending
machines, which nothing trusts, until it expires.

This changes `fleet.md`'s single-use invite per machine, which needs something to mint one for
each boot. A single-use invite still works.

### Pending

The installer joins by itself when it boots with an invite. It's named `pending-` and the short
node id `starmole status` prints (ten characters), so two installer boots never share a name,
even on the same hardware.

Its agent answers `facts`, `status`, `logs`, `dmesg`, `units` and `install`, and only to the
callers its image allows (admins by `group:` or `node:`, never by tag). starmole denies what no
rule allows, so `tag:pending` gets nothing unless someone writes a rule broad enough to match it;
the docs warn against `from = "*"` for that reason. Facts carry what identifies the hardware: the
SMBIOS UUID, the system and disk serials, and the TPM's endorsement key.

```sh
wrath machines pending
```

lists the pending machines starmole knows, with their facts in one line each, and says which
entry of `machines.toml` each one matches.

A pending certificate is renewed while the machine runs, for a week at most: the enrolment invite
sets a deadline in each record it issues (`--renew-until 7d`) that renewal won't sign past. A
machine nobody accepts drops off by itself, and nothing has to be cleaned up. The deadline belongs
to the record, so it suits a contractor's laptop or a temporary machine just as well; starmole
gives tags no lifecycle of their own.

### Accepting

```sh
wrath machines accept pending-a2be74b18e --as n1 --role control-plane
```

reads the facts through the agent and writes n1's entry in `machines.toml`, with the hardware it
was accepted on:

```toml
n1 = { role = "control-plane", address = "192.168.110.11", uuid = "4c4c4544-0042-..." }
```

That's a change to the repository, reviewed like any other. Accepting doesn't change what the
network trusts: the next step does, once the machine has a key worth trusting.

The UUID is for matching, not proof: anyone can set it, and a cloned disk has the same one. A
pending machine whose UUID is in `machines.toml` shows as "looks like n1". Proof comes from the
TPM's endorsement key later (roadmap step 10), and matching on that is what may one day accept a
machine without a person. A UUID alone never does.

### Installing through the agent

```sh
wrath install --host pending-a2be74b18e
```

finds the machine's entry by its UUID (`--name n1` when there's none), and then:

1. Builds the system on the operator's machine, or fetches it from a cache, and sends it the way
   `apply --host` does, checked against its content.
2. Decrypts the machine's identity with the operator's key and sends it, so no passphrase and no
   configuration are left on the stick.
3. Has the stick make the installed system's node key on the target disk and return its public
   half.
4. Gets that key a certificate for n1 with its role's tags, from the operator's issuer, replacing
   whatever key had n1 before (below).
5. Runs `install --built` on the stick with all of that, and reboots.

The machine comes up as n1, already in the network, with its secrets readable. The installer's
pending key is never certified for anything and expires.

`install` is a grant of its own, apart from `push`. It's on installers, never on installed
systems; wiping an installed machine is `fleet.md`'s `wipe`, through base.

### One key per name

When two keys hold a name, the name stops working in commands and `name:` rules until one is
revoked. Refusing the ambiguous name is the safe way to fail, and starmole keeps it. An issuer
already refuses a name it has on record unless told `--replace`, so two keys can only get the
same name through certificates one issuer doesn't know about: signed by hand, or by another
issuer. starmole has no central authority, so it can't catch that across issuers.

wrath certifies every machine's name with `--replace`, which revokes the key that had the name
first. A reinstall moves n1 from the old key to the new one in one step. Only the network key
signs revocations, though: a delegated issuer's `--replace` warns and leaves the old certificate
valid until it ends. So `wrath install` certifies through the node holding the network key, or
through an issuer that forwards the revocation to it (not built yet).

Old keys go away by themselves:

- A pending key expires within a day of its machine going quiet.
- A replaced key is revoked when it's replaced, until its certificate would have ended. The entry
  then drops off the revocation list by itself.
- An installed machine that's off longer than a certificate lasts (30 days) drops off, and comes
  back pending. Re-enrolling it signed by its identity, which it still has, is the coordinator's
  part of `fleet.md`.

```sh
wrath machines remove n1
```

revokes n1's key and takes its entry out of `machines.toml`. starmole drops revocations whose
time has passed, and since 0.3.3 `--replace` revokes only until the old certificate's end, so
a reinstall leaves nothing behind. An explicit `starmole revoke` stays permanent, as that's the
case where a key was stolen.

## In the core, and outside it

In wrath: `machines invite`, `pending`, `accept` and `remove`; `install --host`; the agent's
`install` verb and grant; install making and placing the node key. In starmole, since 0.3.3:
a use count and pending naming on invites, and `--replace` revoking only until the old
certificate ends; still to come, a renewal deadline on records. Coming back pending after 30
days off stays out of starmole: an ended certificate only means "not a member", and enrolling
again by identity is wrath's. In grapes: the installer joining with an invite from the kernel
command line or a configuration partition, and its key in `/run`.

## Order

1. `wrath install --join FILE` places an invite from `starmole invite --name n1 --replace`,
   and the installed system joins with it at its first boot. The key is still new per install,
   made by starmole when it first starts. This ends the second SSH step in the lab.
2. The agent's `install` verb and `wrath install --host`.
3. `machines accept`, `pending` and `remove`, and `uuid` in `machines.toml`.
4. The installer joining by itself with an enrolment invite (starmole 0.3.3) from the kernel
   command line or a configuration partition, and the renewal deadline in starmole. This ends
   the first SSH step.
5. Base and `wipe` from `fleet.md`, and a machine that comes back matched by its TPM, with the
   coordinator.

Each step gets a VM scenario: three machines from blank disks to a cluster with no SSH at all is
the one that says it's done.

## Rejected

- Keeping the node key across installs, on the disk or in the repository. It would tie the
  network's view of a machine to more than one install, and the repository would hold another
  secret per machine.
- A fresh identity on every install. Every secret would need encrypting again, by something that
  can read them all.
- The network key on machines or in the network-boot service. It signs certificates for good;
  it stays with the people who run the network.
- An open, unauthenticated API on installers for the first contact. A pending machine in starmole
  shows the same facts, to callers who are signed in, with no port open.
- The SMBIOS UUID as proof of which machine it is. It's easy to set and copied with a disk.
- Naming a pending machine by its UUID. Two boots of the same hardware would share a name.
- A machine joining with a key of its own and waiting for approval, with no invite. Members turn
  away a key with no certificate, so nobody could read its facts; the issuer would keep state for
  strangers; and anyone could fill the pending list. The invite limits who can knock.
- Lifecycle by tag in starmole (`tag:pending` expiring). Tags are labels for rules; deadlines go
  on the record.
- Names unique across the whole network in starmole. It would need a central store.

## Open

- A motherboard replaced: a new UUID and TPM for the same machine. Probably `accept --as n1
  --replace`, saying what changed.
- A machine back after more than 30 days off: pending until accepted again, or signed back in by
  its identity once there's a verifier.
- Where an operator without a coordinator sees pending machines arrive: `machines pending` is a
  list, not a notice.
