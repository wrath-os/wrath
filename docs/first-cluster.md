# Your first cluster

A few blank machines and a USB stick become a Kubernetes cluster with an app on it:

1. You describe the machines in a few files on your laptop.
2. You boot each machine from the stick and install it from the laptop, over SSH.
3. One command makes a cluster of them.
4. You run an app, change something on every machine, and switch one off to see that the app doesn't
   mind.

You need to know your way around a terminal and SSH. If Kubernetes is new to you, it's enough to
know that it runs your apps on a group of machines, called nodes, and moves them when one is gone.

It takes an hour or so, most of it waiting for machines to boot and copy. The files are also in
[`examples/first-cluster`](https://github.com/wrath-os/wrath/tree/main/examples/first-cluster) in
wrath's repository. A test follows this page from blank machines to a cluster, in VMs so far, so if
something here doesn't work on yours, please [tell us](https://github.com/wrath-os/wrath/issues).

## How many machines, and which

Any you have: old PCs, small boxes, servers, VMs or a mix. They don't have to be alike, since wrath
makes a hardware profile of each. The page calls them n1, n2 and n3, so put your own names and
addresses in, and as many as you have:

- **One** makes a small cluster of its own, which is fine to start with. It's gone while that
  machine is off.
- **Two** should be a control plane and a worker. With two control planes, losing either one stops
  the cluster.
- **Three** control planes, as here, are the fewest that go on when any one of them is gone.
- **More than that:** keep three control planes and make the rest workers.

A control plane runs the cluster itself, and a worker only your apps. For workers, copy
`roles/node.toml` below to `roles/worker.toml`, and leave out `control_plane` and `workloads`.

## What you need

- x86_64 machines with UEFI, 4 GB of memory or more and a disk each **that can be erased**. Turn off
  Secure Boot in their firmware, or they refuse the stick. A TPM 2.0 unlocks the disk for you.
  Without one, leave `[unlock]` out below, and type the passphrase each time the machine starts.
  With Secure Boot off, someone holding the machine can get the key from its TPM. That's fine for
  trying this at home, and [Disks and encryption](disks.md#secure-boot) has how to close it.
- A wired network they and your laptop are on, with DHCP. This page has them in `10.0.0.0/24`.
- A USB stick. You use it for one machine after the other. A VM can have the image attached as a
  disk instead.
- A Linux laptop with wrath (see [Getting started](getting-started.md)), `kubectl` and an SSH key.
  The commands here say `wrath`, so link the one you built into a directory on your `PATH`, as with
  `ln -s "$PWD/target/release/wrath" ~/.local/bin/`. Don't copy it, or it builds into the directory
  you run it in. If you have no key yet, `ssh-keygen -t ed25519` makes one.

Give each machine a fixed address in your router, by its MAC address, which the firmware shows, and
the router too once the machine has been on the network. The nodes of a cluster know each other by
address, so theirs shouldn't change. Here they are `10.0.0.11`, `10.0.0.12` and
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

Make a directory for the configuration, and a repository of it if you like. Run the commands on the
rest of this page in it. This is all of it:

```text
lab/
├── common.toml
├── machines.toml
├── roles/node.toml
├── installer/system.toml
└── web.yaml
```

`common.toml` has what any machine of yours would: an encrypted disk that the TPM unlocks, an
address by DHCP, and your SSH key. Put your own public key in it, which `cat ~/.ssh/id_ed25519.pub`
prints:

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

`roles/node.toml` is what a machine of the cluster is. All three are control planes here.
With no workers they have to run your apps too, which is what `workloads` says:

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

kubectl will talk to the address of n1, and stop when n1 is off, though the cluster goes on. To
avoid that, if you can make DNS names on your network, make one with the address of every control
plane. It could be `lab.home.arpa`, with `10.0.0.11`, `10.0.0.12` and `10.0.0.13`. Add it at the end
of `roles/node.toml`:

```toml
endpoint = "lab.home.arpa"
```

The certificates then have that name, and kubectl tries the next address when one doesn't answer.
You can also add it later, with `wrath apply` and a new kubeconfig.

And `machines.toml` lists the machines, each with its role and a hardware profile: a file with the
drivers and firmware it needs, which wrath writes for you further down.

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

The first two commands pin what it's built from, in `installer/wrath.lock`. Then build it and write
it to the stick, in place of `/dev/sdX`. This erases the stick, so check the device twice, with
`lsblk`:

```sh
wrath -C installer check
wrath -C installer update wrath
wrath -C installer build --image -o installer.img
sudo dd if=installer.img of=/dev/sdX bs=4M status=progress conv=fsync
```

## Install them

Boot n1 from the stick. Most machines have a boot menu for that, often on F12 as they start. A
minute or so later you should reach it:

```console
$ ssh n1 hostname
installer
```

Have it say what hardware it has, and pin wrath and its packages, so all machines get the same
ones:

```sh
mkdir -p hardware
ssh n1 wrath status --inventory --profile > hardware/n1.toml
wrath -C . check
wrath -C . update wrath
```

Then install it. wrath shows which disk it will erase, asks for a passphrase for it, and asks once
more before it touches anything:

```sh
wrath -C . install --host n1 --name n1
ssh n1 poweroff
```

The passphrase is for when the TPM can't unlock the disk, such as after a firmware update, so keep
it. Install also prints a recovery key, shown once, which opens the disk when you've lost the
passphrase. Keep that too, somewhere other than the laptop. A disk with partitions on it is refused
unless you add `--wipe`.

Take the stick out and turn n1 on. It starts from its own disk now, with an SSH host key of its own,
so forget the stick's:

```console
$ ssh-keygen -R 10.0.0.11
$ ssh n1 hostname
n1
```

Now do the same with the others. They need no `check` or `update`, since everything is pinned:

```sh
ssh n2 wrath status --inventory --profile > hardware/n2.toml
wrath -C . install --host n2 --name n2
ssh n2 poweroff
# Take the stick out, and turn n2 on.
ssh-keygen -R 10.0.0.12
```

## Make the cluster

The machines are ready for a cluster but in none, so make one of them:

```sh
wrath -C . cluster create lab n1 n2 n3 --keys-for ~/.ssh/id_ed25519.pub
```

It shows what it found and asks before it does anything. A few minutes later you have a cluster, and
a file called `lab-keys.age` with a copy of its keys, which only your SSH key opens. Keep it
somewhere safe. With a [snapshot](kubernetes.md#look-after-it) of the cluster, it's what brings it
back if you ever lose every control plane.

See how it's doing, and set up kubectl:

```sh
wrath -C . cluster status lab
mkdir -p ~/.kube
wrath -C . cluster kubeconfig lab > ~/.kube/lab
export KUBECONFIG=~/.kube/lab
kubectl get nodes
```

All of them should be `Ready`. The kubeconfig is what kubectl signs in with. It works for 12 hours,
and then you ask for another. `export` holds for that terminal, so run it again in a new one.
[Kubernetes](kubernetes.md#use-it) has better ways to let people in for longer.

To see how the machines themselves are, and the cluster with them, ask them all at once:

```sh
wrath -C . machines
```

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

Try it a few times, and you get the names of both pods. It works with any node's address,
whichever machines the pods are on.

## Change something

From here on you change the machines by changing their configuration. Say each should take more
pods, the units Kubernetes runs apps in. Add this to `roles/node.toml`:

```toml
[services.kubernetes.kubelet]
maxPods = 200
```

See what that does to a machine, and then change all of them:

```sh
wrath -C . plan --host n1
for n in n1 n2 n3; do wrath -C . apply --host $n --yes; done
```

Each one restarts its kubelet, the program that runs its pods, once no other node is busy with an
upgrade and the cluster is well, so it would be fine to start them all at once too. For an upgrade
that needs a reboot, a node first moves its pods away. If a machine turns out worse than it was,
`wrath rollback --host n1` takes it back.

## Switch one off

This needs a machine the cluster can do without: one of three control planes, or a worker.

Pull the plug on n3, or run `ssh n3 poweroff`, and keep asking for the page:

```sh
while sleep 1; do curl -m 2 http://10.0.0.11:30080/hostname; echo; done
```

For up to a minute some requests can fail, if n3 had one of the pods. Then Kubernetes notices that
it's gone, and the rest go to the pod that's left. `wrath -C . cluster status lab` says what's
wrong. Switch n3 on again and it comes back by itself.

## When something doesn't work

- **The machine doesn't start from the stick:** see that Secure Boot is off, and pick the stick in
  the boot menu, as a UEFI device if it's there twice.
- **`ssh n1` finds nothing:** see in your router which address the machine got.
- **`ssh n1` says `Permission denied`:** the key in `installer/system.toml`, or in `common.toml`
  once it's installed, isn't yours. For the first, fix it and make the stick again.
- **`ssh n1` says the host key changed:** that's expected after an install. Run the `ssh-keygen -R`
  above.
- **The cluster isn't well:** `wrath -C . cluster status lab` says what's wrong, and on which
  machine.

## What it doesn't have yet

- **Storage.** Pods can use a node's own disk, but nothing makes volumes for them. That takes a
  storage system you install in the cluster. Some of those want programs or kernel modules on the
  node too, so check what yours needs.
- **A way in from outside.** A node port is fine at home. Names and certificates take an ingress
  controller, and an address that moves between nodes takes a load balancer.
- **One address for the API.** Without [`endpoint`](#describe-the-machines), kubectl stops when n1
  is off. With it, kubectl goes through the addresses the name has. An address that moves to a
  control plane that's up takes something of your own, such as keepalived or a load balancer.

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
