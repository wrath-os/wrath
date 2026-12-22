# 0071: Resetting a machine: base, proof by TPM, and signing in by identity

Status: accepted, 2026-12-22.

## Context

0070 enrols a blank machine through its agent, with an operator's machine doing the trusted part:
decrypting the identity and certifying the new node key. Its last step leaves three things from
`fleet.md` unbuilt:

1. Reinstalling a running machine needs a USB stick or the network boot, and a person at the
   operator's machine for the whole install.
2. A pending machine whose UUID matches `machines.toml` only "looks like n1". Nothing proves it.
3. A machine that comes back after a wipe, or after more than 30 days off, has no way back in
   without a person, since only the operator's issuer certifies names.

starmole stays out of the hardware. Its node key is ed25519, used in every handshake, and TPM
support for ed25519 is patchy. So wrath proves which machine it is and tells starmole the result.
A delegated issuer can't revoke in starmole 0.3.4. What works is a short certificate that the
issuer stops renewing, with `starmole revoke` by the network key kept for emergencies.

## Decision

### Base

Base is the machine's own configuration as a live system, the one an image of it boots, on a
partition of its own that holds no secret:

```toml
[disks.main]
partitions.base = { size = "8G", base = true }
```

Each generation carries its base, so caches, `install --host` and pushes bring it along. Install
writes it, and a switch writes it again when it changed, so it doesn't fall behind on kernels. Its
boot entry goes last and is never the default, and it's removed while the partition is written, so
a write cut short leaves the current generation booting. Choosing base in the boot menu at the
console gives the installer a stick would, which reinstalls a desktop with no stick at all. Base
boots from a plain kernel and initrd for now, so not yet with Secure Boot on.

When the machine has a TPM, install also writes the identity to the ESP, sealed by the TPM with
`systemd-creds encrypt --with-key=tpm2` and no PCR policy beyond the TPM itself. Base can unseal it
on that hardware and nowhere else. This is what lets a reset reinstall without anyone decrypting
the identity. Someone holding the whole machine already gets as much from its TPM unlock, and a
disk taken out of it carries a blob that's useless anywhere else. Without a TPM nothing is
written, and a reset needs an operator's machine, as in 0070.

### Resetting

```sh
wrath machines reset n1
```

asks n1 to wipe its data disks and install again, keeping its identity and name. Through the
agent:

1. The operator's machine signs a request naming the machine's name, node id and UUID, and an
   expiry ten minutes away, with `ssh-keygen -Y sign` in a namespace of its own and a key the
   machine lists in `updates.signed_by`, the keys 0066 takes releases from. Neither a wrong host
   name nor a compromised coordinator can reset a machine, since the request names exactly one
   and expires. With it goes a single-use enrolment invite, made where the command runs, which
   base joins starmole with as a pending machine. A pending invite grants nothing.
2. The agent's `reset` grant lets a caller ask. The agent checks the signature against the
   signers in its configuration, writes the request and the invite to the ESP and boots base once
   (`systemctl reboot --boot-loader-entry=base.conf`). If base doesn't come up, the next boot is
   the current generation again.
3. Base checks the request a second time against the signers each switch writes to the ESP, with
   the name and UUID; the node and the expiry were the agent's to check, since base has a key of
   its own and booting takes a while. It removes the request, so it's never acted on twice, runs
   `cryptsetup erase` on the encrypted data partitions, `blkdiscard` with `--clean`, and takes the
   data partitions off the disk. It then joins starmole with the invite. Until the sign-in service
   is there, the operator installs it with `wrath install --host`, which lays the data partitions
   out again beside the ESP and base, and base opens the sealed identity itself, so no passphrase
   is asked for the machine's keys. Later, base installs the system the request names by itself:
   fetched from the machine's caches, with the identity it unsealed and a new node key.

A desktop or laptop has no rule granting `reset`, so nothing can reset it from the network. A
reset of a machine without a TPM stops at pending, and the operator finishes it with
`wrath install --host`.

`wrath machines remove n1 --wipe` is a reset that nothing expects back. Base erases the disks,
removes the sealed identity, clears the TPM where the firmware allows it, and powers off. The
name's key is revoked as `remove` already does.

### Proof by TPM

`accept` records the TPM's endorsement key next to the UUID:

```toml
n1 = { role = "control-plane", uuid = "4c4c4544-...", tpm = "sha256:9f2c..." }
```

The endorsement key alone proves nothing, since anyone can read it from the machine and report it.
Credential activation does. The operator's machine makes a challenge for the key and for an
attestation key the machine makes from the same hierarchy, and the agent's `attest` verb answers
it, for whoever may read `facts`. Only that TPM can open the challenge. `accept` proves it too
before it writes the digest. `machines pending` then shows "is n1" in place of "looks like
n1", and `install --host` picks the entry without `--name`. The challenge is made with
`tpm2_makecredential`, which runs without a TPM, from a package in the store. The core holds no
TPM code.

### Signing in by identity

A machine with its identity proves who it is by signing with it. The identity is the SSH host key,
and the repository already has its public half for every machine. starmole has the rest: an auth
service, a node holding an issuer certificate, certifies the key that connects to it once a
verifier says what the proof it brought is worth, and a daemon with a credential helper signs in
by itself whenever it has no certificate and before the one it got ends. wrath is both ends:

```text
machine (no certificate, or one ending)       auth service (an issuer certificate, no secrets)
  [credential] helper = wrath machines             [exchange.verifiers] wrath =
    sign-in --prove: its name, node id and           wrath machines sign-in --verify: the node
    the time, signed by its host key  ─────────►     is the one connecting, the proof is fresh,
                                                     machines.toml lists the name, and its
                                                     host key in the repository signed it
  a certificate for n1, its role as its  ◄──────   tag, a day long
```

The grapes starmole module sets both: `sign_in = true` on machines and `sign_in_service = PATH`,
a checkout of the repository, on the auth service. Whoever holds the network key names that node
an auth service for the kind `wrath`, limited to the fleet's names and tags, with `starmole net
auth add`. It holds no key that decrypts secrets or signs releases. This is the first piece of
the coordinator in `fleet.md`. The rest (heartbeats, rollouts, approvals, the fleet view) comes
later and builds on it.

Anyone may connect to an auth service. A machine finds it in the network policy, which its daemon
learns when it first joins and keeps on disk, so a machine back after more than 30 days off signs
in with nobody letting it in: its certificate has ended, but its identity hasn't. A reset carries
what the daemon learned to the new install. A machine just installed has learned nothing yet, so
it joins the first time with an invite.

Certificates from signing in last a day, and the daemon signs in again two thirds in. Removing a
machine from `machines.toml`, or making it a new identity, which replaces the public half the
repository has, stops that, and the machine drops off within a day. A revoked identity is one the
repository no longer has, so no separate list is kept. A stolen key that has to be cut off sooner
is revoked with the network key.

### The whole path

With signing in and a TPM, `wrath machines reset n1 --install` is one command and nobody waits
on it. The operator signs a request naming the system the machine runs. The agent copies that
system, and what its starmole daemon learned of the network, to base and hands over. Base wipes
the disks and installs it, with the identity it unseals and a passphrase nobody is told, as the
TPM unlocks the disks. The new install signs in with a new node key, and the machine comes back
as n1 with its secrets readable, with nothing fetched from the network. Without signing in,
a reset comes back pending and the operator finishes it with `install --host`. Without a TPM
the operator also sends the identity, as in 0070.

### What starmole needs first

In starmole 0.3.4 a second certificate for n1 from the same delegated issuer makes the name
ambiguous until the first one ends, and the old key keeps its tags for that long. starmole gains a
small rule: of two certificates from the same issuer for the same name, the one issued later
supersedes the other, for its name and its tags. Certificates from different issuers still
conflict. The wire format and IPC don't change. Until that rule is there, a machine installed
again leaves its name ambiguous for up to a day, until its old certificate ends, and the old key
keeps its tags that long; node ids work meanwhile.

A node with no certificate learns no network policy, so it can't find the auth service before it
has joined once. starmole could take the auth service from `config.toml`, as it takes peers, and a
machine would then sign in at its first boot with no invite.

The issuer is the auth service's own node key, so the service keeps it across restarts and
upgrades. An auth service installed again gets a new key, and a name it certifies stays
ambiguous until the certificate from the old key ends, within a day.

## In the core, and outside it

In wrath: the base entry in install and apply, the sealed identity, `machines reset`, `remove
--wipe`, `reset --install`, the agent's `reset` and `attest` verbs, `tpm` in `machines.toml`,
and `machines sign-in`, starmole's credential helper and verifier. In grapes: base's erase
and install unit, signing in on the starmole module, and tpm2-tools packaged. In starmole: the
same-issuer rule above, and later an auth service named in `config.toml`. Signing in otherwise
uses starmole's auth services, which exist.

## Order

1. Base: the boot entry, kept in step by apply, and the identity sealed to the TPM. Scenario:
   choose base in the boot menu, and it comes up pending.
2. `machines reset` and `remove --wipe` with a signed request, finished by the operator with
   `install --host`, which uses the sealed identity when it's there. Scenario: reset n1 in a VM
   with a software TPM, back as n1 with its secrets readable.
3. Proof by TPM: `attest`, `tpm` in `machines.toml`, "is n1" in `machines pending`.
4. Signing in by identity, and resetting with nobody waiting. Scenario: a machine that joined
   once is reset with `--install` and comes back signed in, with no operator step.
5. Three machines from blank disks to a cluster with no SSH (0070's closing scenario).

## Rejected

- A starmole key bound to the TPM. starmole stays generic, and a wipe would lose the key anyway.
- Keeping the node key across a reset. As 0070 says, the network's view shouldn't outlive the data.
- Revocation lists of a delegated issuer's own, for now. They change starmole's certificate format,
  gossip and verifier. Short certificates that the issuer stops renewing cover a reset and a
  removal. A stolen key goes to the network key.
- The sign-in service decrypting the identity. It would hold the key to every machine's secrets.
- An invite written to base for machines with a TPM. Anyone who reads the disk in that window
  could take the machine's place. Without a TPM it stays the fallback 0070 already has.
- The UUID or endorsement key, on their own, as proof.

## Open

- A motherboard replaced: a new TPM, so the sealed identity is gone and the endorsement key
  changes. `accept --as n1 --replace` through an operator, as 0070 has it.
- Who may sign reset requests, if not the release signers: maybe a role of their own in the
  signers file.
