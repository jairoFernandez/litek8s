---
title: "A second node: a ThinkPad, a flaky USB port and a dead CMOS battery"
description: "Adding a ThinkPad Yoga 12 to a Proxmox home lab: quorum votes, a USB Ethernet adapter that kept dropping, and a VM that could not migrate live."
date: 2026-12-23
tags: [home lab, proxmox, hardware, ha]
docs: [ha, multi-node]
translation: es/un-segundo-nodo-una-thinkpad
series: homelab
draft: true
---

In the previous part, a 2012 MacBook Pro ended up running Proxmox and three
VMs, lk1, lk2 and lk3, with a litek8s control plane replicated over Raft.
It worked, but all three servers lived on the same hardware. If the Mac
goes down, the "highly available" cluster goes down with it.

The obvious fix was another machine. We had a 2015 ThinkPad Yoga 12 in a
drawer. This is how it became the second node, including everything that
did not work the first time.

## The machine

| | MacBook Pro 2012 (`pve`) | ThinkPad Yoga 12 (`pve2`) |
|---|---|---|
| CPU | i5-3210M, Ivy Bridge, 2 cores / 4 threads | i7-5600U, Broadwell, 2 cores / 4 threads |
| RAM | 16 GB | 8 GB (its maximum) |
| Disk | 512 GB SSD + 500 GB HDD | 512 GB ADATA SU800 SSD |
| Network | built-in Ethernet | **no wired port** |
| IP | 192.168.0.139 | 192.168.0.140 |

The SSD was a spare: 2.5", SATA, 7 mm thick, the size the Yoga's bay
takes. SMART said it was healthy: about 6,700 power-on hours, zero bad
sectors, almost no wear.

The Yoga 12 has no Ethernet port, and Proxmox cannot bridge VMs over
Wi-Fi. So it got a USB 3.0 to Gigabit adapter with the most common chip
around, a Realtek RTL8153 (`0bda:8153`). Linux supports it out of the box.
That adapter would cause most of our trouble.

## The clock battery

Before we installed anything, the ThinkPad booted asking for the date.
That is the CMOS battery: when it is dead, the BIOS forgets the time and
its settings whenever the machine loses power. It was back on factory
defaults, which included virtualization (VT-x) **turned off**. F1, set the
date, enable *Intel Virtualization Technology* again.

The time does not matter: Proxmox fixes it over NTP at boot. What matters
is that after a power cut that drains the main battery, the ThinkPad
**stops at that prompt waiting for a key**. A server that needs someone to
press Enter is not a server. Until the battery is replaced, the charger and
the main battery keep the clock alive.

## Proxmox with two nodes: the voting problem

We installed Proxmox 9.3 from the same USB stick as the Mac and updated it
to 9.3.1 so both matched. One decision left: two independent Proxmox hosts,
or a cluster?

A Proxmox cluster needs a majority of votes (quorum). With two nodes of one
vote each, when one goes off the other loses its majority and locks up: it
cannot start VMs or change any configuration. VMs already running keep
running.

We chose the cluster, for the single web UI and to be able to move VMs,
with an uneven split. The Mac is the main node, so it gets two votes:

```
nodelist {
  node {
    name: pve
    nodeid: 1
    quorum_votes: 2
    ring0_addr: 192.168.0.139
  }
  ...
```

| If this goes off… | Votes left | Result |
|---|---|---|
| the ThinkPad | 2 of 3 | nothing: the Mac keeps quorum |
| the Mac | 1 of 3 | the ThinkPad cannot start, stop or change VMs |

Two details before joining. A node has to join **with no VMs**, so the VMs
come later. And the `hdd` storage, the Mac's hard disk where backups go,
was restricted to `pve` (`nodes pve` in `storage.cfg`); otherwise the
ThinkPad would treat it as its own and fail looking for it. `pvecm create
homelab` on the Mac, the join of `pve2` and the vote change all happened
without restarting lk1, lk2 or lk3.

## The alarm that does not wake it

The Mac powers off at 00:00 and comes back at 07:00 with a real-time clock
(RTC) alarm. The plan was the same for the ThinkPad. A short test: it
powered off at 20:11 with the alarm set for 20:14. At 20:18 it was still
off. This ThinkPad ignores the RTC alarm when powered off, and it took the
power button to bring it back.

The alternative was suspending it at night, but suspend had already failed
as a schedule on the Mac, and a USB network adapter was one more thing that
might not come back. So **the ThinkPad stays on 24/7**. It draws little
power, and that choice has consequences.

We also capped battery charging, since a battery held at 100% on the
charger all day wears out. The kernel exposes the ThinkPad thresholds, and
a `oneshot` service sets them at every boot:

```sh
echo 75 > /sys/class/power_supply/BAT0/charge_control_start_threshold
echo 80 > /sys/class/power_supply/BAT0/charge_control_end_threshold
```

The first read-back returned odd numbers and we did not know whether the
firmware honored it. Shortly after, the battery stopped at 80%,
`Not charging`. Two days later it reads 78%.

## The adapter that kept dropping

A minute after booting, the ThinkPad vanished from the network. Our first
suspect was heat: nearly idle it read 76 °C, at boot it hit 87 °C, and this
model's fan sensor cannot be read. A ThinkPad shutting down from heat fit
the picture.

The screen said otherwise. The machine had not rebooted. The USB adapter
kept disconnecting and reconnecting by itself, and when it came back Linux
saw it but **did not put it back into the `vmbr0` bridge**. `nic0` and
`vmbr0` stayed `DOWN`, and Proxmox had no network. The kernel log of that
boot:

```
r8152-cfgselector 3-1: USB disconnect, device number 2
r8152-cfgselector 3-1: USB disconnect, device number 3
r8152-cfgselector 3-1: USB disconnect, device number 4
...
```

**13 disconnects in 26 minutes.**

The first suspect was USB power saving, the most cited cause for RTL8153
drops on Linux. We turned it off on the kernel command line: no
autosuspend, and quirk `k` (no Link Power Management) for that chip.

```
usbcore.autosuspend=-1 usbcore.quirks=0bda:8153:k
```

It kept happening: 3 disconnects in the next 4 minutes. Meanwhile we added
a safety net. `vigila-red` ("network watch") is a systemd timer that every
15 seconds checks whether the adapter fell out of the bridge and, if so,
runs `ifreload -a`:

```sh
n=/sys/class/net
if [ -e $n/nic0 ] && { [ "$(cat $n/nic0/operstate)" != "up" ] \
    || [ ! -e $n/vmbr0/brif/nic0 ] \
    || [ "$(cat $n/vmbr0/operstate)" != "up" ]; }; then
  logger -t vigila-red "nic0 fuera de vmbr0 o caida; ifreload -a"
  /usr/sbin/ifreload -a
fi
```

Each drop went from "no network until someone reboots it" to about 30
seconds. The disconnects were clean, with no error before them: something
physical. We moved the adapter to the other USB port:

| | Port 1 (`3-1`) | Port 2 (`3-2`) |
|---|---|---|
| Disconnects | 13 in 26 min; 3 in 4 min with the USB tweak | **0 in the next 28 h** |
| Times `vigila-red` acted | 3 | **0** |

It was the port. The kernel tweak and the watchdog stayed: they do no harm,
and they cover the case where it happens again.

## Watching the temperature

Heat was not the cause, but the numbers were high for an idle machine. The
ThinkPad got the same watchdog the Mac already had. It runs every minute
and reads the `x86_pkg_temp` thermal zone:

- above **85 °C** for 3 minutes: a warning through Proxmox's notification
  system (at most one an hour);
- above **95 °C** for 3 minutes: an orderly shutdown;
- back under 75 °C: a notice that it is normal again.

Because the ThinkPad is in the cluster, it inherited the Mac's notification
settings with no extra work, and its alerts reach the same channel. In the
messages the fan shows as `? rpm`.

## Moving lk3 to the ThinkPad

With the network stable, we moved lk3 to the ThinkPad so the litek8s
cluster finally had servers on two physical machines. It was not one click.

**The snapshot.** lk3 had a snapshot (`limpio`, "clean") on `local-lvm`,
and Proxmox does not live-migrate a local disk that has snapshots:

```
online storage migration not possible if non-replicated snapshot exists
```

We deleted lk3's. lk1 and lk2 keep theirs.

**The CPU.** The VMs use `cpu: host`: they see the real CPU with all its
extensions. Live-migrating a VM from Ivy Bridge to Broadwell leaves a
running process that already picked its instructions on the old CPU. Old
to new usually works; new to old is what tends to hang, and we did not
want to find out with a Raft node. We migrated it powered off: 40 GB in 6
minutes (117 MB/s, gigabit's ceiling) and about 10 minutes with lk3 out.
lk1 and lk2 held quorum meanwhile. Live migration later would need a common
CPU model such as `x86-64-v2-AES`, at the cost of one reboot.

**The cloud-init.** On pve2, lk3 would not start. Its config pointed at a
cloud-init snippet (`cicustom`) stored on `hdd`, which only exists on the
Mac. It only installed packages on first boot, so we removed it, and
checked nothing changed inside the VM: its SSH host keys were still the
ones from when it was created.

It rejoined on its own: `kubectl get nodes` showed it `Ready`, and the
load balancer on the Mac marked it available. There is about 1.1 ms between
the Mac and lk3, now over a real cable.

**Backups.** The 22:30 nightly backup covers all three VMs and writes to
`hdd`. Since the move, the pve2 part fails every night:

```
could not activate storage 'hdd': storage 'hdd' is not available on node 'pve2'
```

lk1 and lk2 are backed up; lk3 is not. Two ways out: share the Mac's disk
over NFS, or drop lk3 from the job. Still pending.

## Where it ended up

```
MacBook Pro 2012 · pve · 2 votes      ThinkPad Yoga 12 · pve2 · 1 vote
├── lk1  (litek8s server)             └── lk3  (litek8s server)
├── lk2  (litek8s server)
├── litek8s lb  :6443
└── backups on hdd   (off 00:00 · on 07:00)
```

What the ThinkPad taught us fits in three lines: a USB port can be broken
while the adapter is fine, `cpu: host` ties a VM to its CPU generation, and
not every laptop wakes itself up.

What we had not thought through is the diagram above. Two of the three
litek8s servers live on the machine that powers off every night at 00:00,
and the ThinkPad stays awake, alone, with lk3. That combination gets its
own post in part 4.
