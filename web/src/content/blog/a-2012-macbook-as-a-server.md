---
title: "A 2012 MacBook Pro as a server: Proxmox and an HA litek8s cluster"
description: "A 2012 MacBook running Proxmox, three 1 GB VMs and a litek8s cluster over Raft. What worked, what didn't, and what an Ivy Bridge CPU taught us."
date: 2026-12-23
translation: es/una-macbook-de-2012-como-servidor
series: homelab
tags: [home lab, proxmox, high availability, raft]
docs: [clusters, ha, ui]
draft: true
---

The machine was a mid-2012 13" MacBook Pro on macOS Catalina 10.15.8,
too old for Homebrew, for Lima and for `litek8s dev`. It had 16 GB of
RAM, a 512 GB GIGABYTE SSD and a 500 GB Apple hard disk. We wanted it for
what a dev cluster on a laptop cannot fake: a real install over SSH,
WireGuard between machines, Raft across three servers, and pulling a node
to see what happens.

This is the first part of a series about that home lab. It covers the
server. Part two adds a ThinkPad as a second physical node.

## What we had

| | | as a server |
|---|---|---|
| CPU | i5-3210M, 2 cores / 4 threads, VT-x | no VT-d: no PCI passthrough |
| RAM | 16 GB | plenty |
| disks | 512 GB SATA SSD + 500 GB HDD | system and VMs on the SSD, backups on the HDD |
| network | Broadcom Ethernet, BCM4331 Wi-Fi | the Wi-Fi has no free driver: cable |
| T2 chip | no | Linux installs without a fight |

With two cores, plain Linux and a single node looked like the sane
choice. We went with **Proxmox and three VMs** anyway. What we wanted to
test was a cluster of several machines, and Proxmox gives separate
machines, each with its own kernel and network, plus snapshots: break
something and go back in seconds. The cost is that the VMs share four
threads from 2012.

## Installing Proxmox on a Mac

Rufus is Windows-only, and Proxmox asks for the ISO to be copied as is,
so the USB stick was written with `dd` from another Mac:

```bash
diskutil unmountDisk /dev/disk4
sudo dd if=proxmox-ve_9.3-1.iso of=/dev/rdisk4 bs=4m status=progress
```

Booting from it took a few tries. Hold `alt ⌥` **before** pressing the
power button, with the Mac fully off, and pick **EFI Boot**, the orange
icon. An entry called "Maintenance" is not the USB stick. The installer
lists two disks, and it is easy to pick the wrong one: `/dev/sda` is the
Apple HDD and `/dev/sdb`, the GIGABYTE, is the SSD.

Then, over SSH:

- the `no-subscription` repositories and `apt full-upgrade`;
- `HandleLidSwitch=ignore` in logind, so closing the lid does not suspend;
- `consoleblank=60`, so the screen turns off after a minute;
- the HDD as ext4, mounted on `/mnt/hdd` with `nofail` and added as a
  `hdd` storage for backups, ISOs and snippets.

## Three VMs from a template

A template from the Debian 13 cloud image, and three linked clones with
fixed addresses:

```bash
qm create 9000 --name debian13-tpl --cpu host --cores 2 --memory 4096 --balloon 0 \
  --net0 virtio,bridge=vmbr0 --scsihw virtio-scsi-single --agent enabled=1
qm set 9000 --scsi0 local-lvm:0,import-from=/mnt/hdd/images/debian-13-genericcloud-amd64.qcow2
qm set 9000 --ide2 local-lvm:cloudinit --boot order=scsi0 --ciuser lk --sshkeys /root/mac.pub
qm template 9000

for n in 1 2 3; do id=$((100+n))
  qm clone 9000 $id --name lk$n --full 0
  qm set $id --ipconfig0 ip=192.168.0.14$n/24,gw=192.168.0.1 --onboot 1
  qm start $id
done
```

A cloud-init snippet installs what litek8s needs on each node: `crun`,
`wireguard-tools` and the QEMU guest agent. They are VMs rather than LXC
containers because litek8s runs its own containers with crun and cgroup
v2, and inside LXC that is a container in a container.

## The cluster, in a file

```yaml
apiVersion: litek8s.dev/v1
kind: Cluster
metadata: {name: homelab}
servers:
  - {ssh: lk1, nodeIp: 192.168.0.141}
  - {ssh: lk2, nodeIp: 192.168.0.142}
  - {ssh: lk3, nodeIp: 192.168.0.143}
```

```bash
litek8s cluster apply -f ~/homelab/cluster.yaml
kubectl --context homelab get nodes
```

Three servers over Raft, all three `Ready`. A three-replica nginx put one
pod on each node and the NodePort answered 200 on all three addresses.
From SSH access to the host to a cluster answering took about eight
minutes.

The VMs started at 2 vCPU and 4 GB. Measured with no apps, each node used
about 350 MiB and the litek8s process about 44 MiB. We cut them to
**1 vCPU and 1 GB**, one at a time so quorum was never lost, and they
settled at about 230 MiB of 967. About ten such nodes fit in the Mac. The
real limit is the CPU.

## One address for kubectl

kubectl knows one server per cluster. If that server was lk1 and lk1
went down, the cluster was still up but the laptop could not see it.
litek8s ships a load balancer in the same binary, and we ran it on the
Proxmox host:

```bash
litek8s lb --listen 0.0.0.0:6443 --https-check \
  --server https://192.168.0.141:6443 \
  --server https://192.168.0.142:6443 \
  --server https://192.168.0.143:6443
```

It passes whole TCP connections, without decrypting them, to a server
whose `/readyz` answers. Running it on the host adds no new single point
of failure, since all three VMs live there anyway. We tested it by
stopping the API server on lk1, the leader. The balancer marked it
`not ready`, Raft elected lk2, and `kubectl get nodes` kept answering.

The API server's certificate does not include the host's address, so the
kubeconfig verifies against `tls-server-name: kubernetes.default.svc`.
There are two traps here: `kubectl config set-cluster --server=…` drops
that field without a word, and `litek8s cluster apply` points the
context back at lk1. Both end in `x509: certificate is valid for
127.0.0.1, ::1, 10.43.0.1`.

## Off at night

The Mac was to switch off at 00:00 and back on at 07:00. We tried three
ways:

| attempt | result |
|---|---|
| suspend with an alarm (`rtcwake -m mem`) | did not wake on its own, and woken by hand its Ethernet stayed down |
| power off with an RTC alarm (`rtcwake -m off`) | powered off and came back on its own 3 minutes later |
| Wake-on-LAN after that power-off | four packets, two broadcasts and two ports: nothing |

The second one worked, with `rtc_cmos.use_acpi_alarm=1` on the kernel
command line. We added it before the test, so we do not know whether it
was needed. A systemd timer at 00:00 runs this:

```sh
wake=$(date -d "07:00" +%s)
[ "$wake" -le "$(date +%s)" ] && wake=$(date -d "tomorrow 07:00" +%s)
backup_running() { ps -eo args= | grep -q '^task UPID:[^ ]*:vzdump:'; }
i=0; while backup_running && [ $i -lt 60 ]; do sleep 60; i=$((i+1)); done
exec /usr/sbin/rtcwake -m off -t "$wake"
```

The wait is for the 22:30 backup, which copies the three VMs to the HDD
in snapshot mode (about 90 s in all, about 350 MB per VM, the last 7
kept). We first used `pgrep -f ":vzdump:"`, but it also matched the shell
running it over SSH and always saw a backup in progress. On power-off,
Proxmox stops the VMs in order; on power-on they come back by themselves
(`onboot`) and the cluster is `Ready` again.

The HDD is a laptop disk that parks its heads to save power. It was at
191,737 load cycles, so it got `hdparm -B 254`, pinned in
`/etc/hdparm.conf`.

## Alerts that actually arrive

A script checks the CPU temperature every minute. Above 85 °C for 3
minutes it warns, at most once an hour. Above 95 °C it shuts the Mac
down. The alerts go through Proxmox's notification system, so the same
channel carries the backup results. We learned a few things on the way:

- Proxmox's direct mail to Gmail bounces (`5.7.1`). Gmail does not accept
  mail sent from a home IP. We switched to a webhook to Telegram.
- HTTP headers are ASCII only, and a `°C` in the title broke the send.
  The title goes inside the JSON body.
- Some sends failed with `timeout: global` after a quiet spell. The
  worker reused keep-alive connections that the router's NAT had already
  dropped. With `Connection: close` they stopped failing.
- Proxmox does not tell you when a node leaves the cluster. Another
  script does, and stays quiet between 23:50 and 07:15.

## The binary that would not start

To try a litek8s fix before releasing it, we installed on lk1 the Linux
binary that CI builds. lk1 went into a restart loop on `SIGILL`. That
build had aws-lc compiled with `shrx`, a BMI2 instruction, and BMI2
arrived with Haswell, a year after this Ivy Bridge. `cluster apply`
stopped at the first server that failed, so lk2 and lk3 were never
touched and the cluster kept its quorum. We put lk1 back on the previous
binary, copied from lk2.

Since then, an unreleased commit gets built the way the release workflow
builds it, with musl, in an `amd64` container:

```bash
docker run --rm --platform linux/amd64 -v "$PWD":/work:ro -w /work \
  -e CARGO_TARGET_DIR=/target -v /tmp/musl-target:/target rust:1.90-alpine \
  sh -c 'apk add -q musl-dev gcc g++ make perl && cargo build --release --locked'
litek8s cluster apply -f ~/homelab/cluster.yaml --binary /tmp/musl-target/release/litek8s
```

On OrbStack it takes about 10 minutes.

## And a tablet as a monitor

There was also a Lenovo tablet with Android 13 and Termux, not rooted.
`unshare -Ur` fails and `/sys/fs/cgroup` is off limits, so it cannot run
containers or be a node. The `linux-aarch64` litek8s binary does run in
Termux, and that is enough for a monitor:

```bash
alias monitor="litek8s ui --context homelab --mouse"
```

With `--mouse`, a tap works as a click and a swipe as the scroll wheel.
The tablet's kubeconfig holds only the `homelab` cluster, mode `600`. It
is an admin certificate: if the tablet goes missing, revoke it.

## What it does not solve

All three VMs live on the same Mac. The cluster survives losing a VM,
not losing the Mac. That takes a second physical machine, which is part
two: a ThinkPad with a USB adapter that drops off on its own, a dead
CMOS battery, and a two-node Proxmox cluster where one node counts for
two votes.
