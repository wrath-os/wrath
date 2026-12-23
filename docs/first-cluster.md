# Your first cluster

Three blank machines and a USB stick become a Kubernetes cluster with an app on it. You describe the
machines once, install them from your laptop over SSH, and make them a cluster with one command.
Then you change something and watch them take turns, and switch one off to see that the app doesn't
mind.

It takes an hour or so, most of it waiting for machines to boot and copy. The files are also in
[`examples/first-cluster`](https://github.com/wrath-os/wrath/tree/main/examples/first-cluster) in
wrath's repository. A test installs three blank VMs from them with the commands on this page, so if
something here doesn't work for you, please [tell us](https://github.com/wrath-os/wrath/issues).

## What you need

- Three x86_64 machines with UEFI, a TPM 2.0, 4 GB of memory or more and a disk each **that can be
  erased**. VMs do fine.
- A wired network they and your laptop are on, with DHCP. This page has them in `10.0.0.0/24`.
- A USB stick, or three to install them all at once.
- A Linux laptop with wrath (see [Getting started](getting-started.md)), `kubectl` and an SSH key.
  The commands here say `wrath`, so put the one you built on your `PATH`.

Give each machine a fixed address in your router, by its MAC address. The nodes of a cluster know
each other by address, so theirs shouldn't change. Here they are `10.0.0.11`, `10.0.0.12` and
`10.0.0.13`, and the machines n1, n2 and n3. Put that in `~/.ssh/config`:

```text
Host n1
  HostName 10.0.0.11
  User root
Host n2
  HostName 10.0.0.12
  User root
Host n3
  HostName 10.0.0.13
  User root
```

## Describe the machines

Make a directory for the configuration, and a repository of it if you like. This is all of it:

```text
lab/
├── common.toml
├── machines.toml
├── roles/node.toml
├── installer/system.toml
└── web.yaml
```

`common.toml` has what any machine of yours would: an encrypted disk that the TPM unlocks, an
address by DHCP, and your SSH key. Put your own public key in it:

```toml
# common.toml
# What every machine has.
[disks.main]
partitions.esp = { size = "1G", format = "vfat", mount = "/boot" }
partitions.system = { size = "rest", encrypt = true }

[filesystems.root]
on = ["main.system"]
subvolumes."@root" = { mount = "/" }
subvolumes."@wrath" = { mount = "/wrath" }

[unlock]
tpm2 = true

[networking]
dhcp = true

[services.ssh]
enable = true

[files."/etc/ssh/authorized_keys.d/root"]
text = "ssh-ed25519 AAAA... you@laptop\n"
```

`roles/node.toml` is what a machine of the cluster is. All three are control planes, so the cluster
goes on when any one of them is gone. With only three machines they should run your apps too, which
is what `workloads` says:

```toml
# roles/node.toml
# A machine of the cluster: a control plane that runs your pods too.
include = ["common.toml"]

[services.kubernetes]
enable = true
version = "1.37"
control_plane = true
workloads = true
node_networks = ["10.0.0.0/24"]
```

And `machines.toml` lists the machines, each with its role and a hardware profile, which you'll make
in a moment:

```toml
# machines.toml
n1 = { role = "node", hardware = "n1" }
n2 = { role = "node", hardware = "n2" }
n3 = { role = "node", hardware = "n3" }
```

## Make the stick

The stick boots a small system that lets you in over SSH. It needs your public key too:

```toml
# installer/system.toml
# The stick each machine is installed from. It lets you in over SSH and has the tools install needs.
packages = ["cryptsetup", "btrfs-progs", "dosfstools"]

[system]
hostname = "installer"

[networking]
dhcp = true

[hardware]
firmware = ["linux-firmware"]

[services.ssh]
enable = true

[files."/etc/ssh/authorized_keys.d/root"]
text = "ssh-ed25519 AAAA... you@laptop\n"
```

Pin what it's built from, build it, and write it to the stick. This erases the stick, so check the
device twice:

```sh
wrath -C installer check
wrath -C installer update wrath
wrath -C installer build --image -o installer.img
sudo dd if=installer.img of=/dev/sdX bs=4M status=progress conv=fsync
```

## Install them

Boot the machines from the stick, and see that you reach them:

```console
$ ssh n1 hostname
installer
```

Each machine says what hardware it has, and wrath makes a profile of that, with the drivers and
firmware it needs. Keep those with the configuration. Then pin wrath and its packages, so all three
get the same ones:

```sh
mkdir -p hardware
for n in n1 n2 n3; do ssh $n wrath status --inventory --profile > hardware/$n.toml; done
wrath -C . check
wrath -C . update wrath
```

Then install them, one at a time. wrath shows which disk it will erase, asks for a passphrase for
it, and asks once more before it touches anything:

```sh
wrath -C . install --host n1 --name n1
wrath -C . install --host n2 --name n2
wrath -C . install --host n3 --name n3
```

The passphrase is for when the TPM can't unlock the disk, such as after a firmware update, so keep
it. A disk with partitions on it is refused unless you add `--wipe`.

Take the stick out and reboot each one. It starts from its own disk now, with an SSH host key of its
own, so forget the stick's:

```sh
for n in 1 2 3; do ssh-keygen -R 10.0.0.1$n; done
```

`ssh n1 hostname` should say `n1`.

## Make the cluster

The machines are ready for a cluster but in none, so make one of them:

```sh
wrath cluster create lab n1 n2 n3 --keys-for ~/.ssh/id_ed25519.pub
```

It shows what it found and asks before it does anything. A few minutes later you have a cluster, and
a file called `lab-keys.age` with a copy of its keys, which only your SSH key opens. Keep it
somewhere safe. With a snapshot of the cluster, it's what brings it back if you
ever lose all three machines.

See how it's doing, and set up kubectl:

```sh
wrath cluster status lab
wrath cluster kubeconfig lab > ~/.kube/config   # replaces the one you have
kubectl get nodes
```

All three should be `Ready`. The kubeconfig works for 12 hours, and then you ask for another.
[Kubernetes](kubernetes.md#use-it) has better ways to let people in for longer.

## Run something on it

`web.yaml` is a small web server, twice, on two different machines, with a port that every node
answers on:

```yaml
# web.yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
spec:
  replicas: 2
  selector:
    matchLabels: { app: web }
  template:
    metadata:
      labels: { app: web }
    spec:
      topologySpreadConstraints:
        - maxSkew: 1
          topologyKey: kubernetes.io/hostname
          whenUnsatisfiable: DoNotSchedule
          labelSelector:
            matchLabels: { app: web }
      containers:
        - name: web
          image: registry.k8s.io/e2e-test-images/agnhost:2.53
          args: ["netexec", "--http-port=8080"]
          ports:
            - containerPort: 8080
          readinessProbe:
            httpGet: { path: /healthz, port: 8080 }
---
apiVersion: v1
kind: Service
metadata:
  name: web
spec:
  type: NodePort
  selector: { app: web }
  ports:
    - port: 80
      targetPort: 8080
      nodePort: 30080
```

```sh
kubectl apply -f web.yaml
kubectl rollout status deployment/web
curl http://10.0.0.11:30080/hostname
```

Try it a few times, and you get the names of both pods. It works with any of the three addresses,
whichever machines the pods are on.

## Change something

From here on you change the machines by changing their configuration. Say each should take more
pods. Add this to `roles/node.toml`:

```toml
[services.kubernetes.kubelet]
maxPods = 200
```

See what that does to a machine, and then change all of them:

```sh
wrath -C . plan --host n1
for n in n1 n2 n3; do wrath -C . apply --host $n --yes; done
```

Each one restarts its kubelet once no other node is busy with an upgrade and the cluster is well, so
it would be fine to start all three at once too. For an upgrade that needs a reboot, a node first
moves its pods away. If a machine turns out worse than it was, `wrath rollback --host n1` takes
it back.

## Switch one off

Pull the plug on n3, or run `ssh n3 poweroff`, and keep asking for the page:

```sh
while sleep 1; do curl -m 2 http://10.0.0.11:30080/hostname; echo; done
```

For up to a minute some requests can fail, if n3 had one of the pods. Then Kubernetes notices that
it's gone, and the rest go to the pod that's left. `wrath cluster status lab` says what's wrong.
Switch n3 on again and it comes back by itself.

## What it doesn't have yet

- **Storage.** Pods can use a node's own disk, but nothing makes volumes for them. That takes a
  storage system you install in the cluster. Some of those want programs or kernel modules on the
  node too, so check what yours needs.
- **A way in from outside.** A node port is fine at home. Names and certificates take an ingress
  controller, and an address that moves between nodes takes a load balancer.
- **An API that outlives n1.** The kubeconfig has n1's address, so kubectl stops when n1 is off,
  though the cluster goes on. Set [`endpoint`](kubernetes.md#use-it) to a DNS name with all three
  addresses to get around that.

We test Cilium for the network, and have no storage system or ingress controller we test yet.

## Where to go next

- [Kubernetes](kubernetes.md): workers, access, backups, upgrades, and Cilium instead of flannel.
- [Upgrading from a repository](setting-up.md#upgrading-from-a-repository): have the machines follow
  your repository, so you push a change and they pick it up in turns.
- [Secrets](setting-up.md#secrets), for the ones the machines themselves need.
- [A cluster over the network](netboot-cluster.md): the same without a stick or a screen, for more
  machines, or ones that are somewhere else.
- [Managing it from somewhere else](installing.md#managing-it-from-somewhere-else): the same without
  SSH, for more machines or more people.
