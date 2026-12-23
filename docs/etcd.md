# etcd

An etcd cluster of its own, for programs that need one. Kubernetes doesn't: its control planes
[run their own](kubernetes.md), so don't enable this on them.

The commands here are a trial of how clusters are made, and may still change. There are no snapshots
yet either, so if you can't lose what's in it, take your own with `etcdctl snapshot save`.

## Prepare the machines

Three machines keep going when one is down, and five when two are. Put the same lines in the
configuration of each:

```toml
[services.etcd]
enable = true
networks = ["10.0.0.0/24"]
```

`networks` says where the members reach each other: which of its addresses a machine uses, and who
the firewall lets in. Nothing says which cluster a machine is in, so etcd is installed and waits.

## Make a cluster

On the first machine, name the cluster:

```console
$ sudo wrath etcd create prod
made the cluster prod, with m1 in it
```

Every other machine takes three steps. It prints a request, a member answers it, and the machine
joins with the answer:

```sh
sudo wrath etcd request            # on m2; prints the request
sudo wrath etcd admit REQUEST      # on m1; prints the answer
sudo wrath etcd join ANSWER        # on m2
```

The answer works only on the machine that asked. If you reach the machines over starmole or SSH, you
can do it all from your own:

```sh
wrath --host m2 etcd join "$(wrath --host m1 etcd admit "$(wrath --host m2 etcd request)")"
```

Add one machine at a time. `wrath etcd status` on any member shows how they all are:

```console
$ sudo wrath etcd status
m1 in prod, since 2026-12-24T09:12:40Z by root
  3 of 3 members answer
  m1  leads
  m2
  m3
```

## Use it

Members answer on port 2379 to anyone in `networks` with a certificate the cluster signed. A
member's own is in `/var/lib/etcd-member/pki`:

```sh
cd /var/lib/etcd-member/pki
export ETCDCTL_CACERT=ca.crt ETCDCTL_CERT=node.crt ETCDCTL_KEY=node.key
etcdctl put greeting hello
```

`etcdctl` is on the machine already. Run this as root, since only root reads the keys.

## Upgrades

Members restart one at a time, also when they all get a new system at the same moment. Before a
switch that restarts etcd, and before the reboot of an automatic upgrade, a machine takes its turn,
and it waits while another member has it, is still joining or isn't well:

```text
waiting: m2 is upgrading, since 2026-12-24T10:02:11Z
```

It gives the turn up when its own etcd is well again and, after a reboot, the boot counts as good.
If that never happens the others go on waiting, so a system that breaks etcd stops at the first
member. So does one that doesn't boot, where the member falls back to the system it had. Once that
member has upgraded to something that works, the rest go on by themselves. To let them go without
that, run `sudo wrath etcd after-upgrade` on it.

`wrath apply --no-guards` doesn't wait, for a cluster that's down anyway. A machine you reboot by
hand doesn't ask, and neither does a rollback or a `wrath try` that ends, so do those one at a
time.

The turn is the key `wrath/turn` in etcd itself. Leave that one alone.

## Take a machine out

```sh
sudo wrath etcd leave          # on the machine; keeps its data aside
sudo wrath etcd forget m3      # on another member, when m3 is gone for good
```

`forget` also ends a turn the machine had. It still has the cluster's keys, so if somebody else may
have them, make a new cluster.
