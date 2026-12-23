---
title: "Three servers, one answer: what a home lab taught litek8s"
description: "A VM at 89% memory that used 270 MB, and two HA bugs a single server never shows: top and the terminal UI saw one node of three. Two releases in a day."
date: 2026-12-23
tags: [home-lab, ha, proxmox, observability, ui]
docs: [ha, observability, ui, clusters]
translation: es/lo-que-un-homelab-le-enseno-a-litek8s
series: homelab
draft: true
---

The lab from the first two parts runs three VMs, lk1 to lk3, with 1 vCPU
and 1 GB each. lk1 and lk2 live on a 2012 MacBook Pro running Proxmox and
lk3 on a ThinkPad. Together they are one litek8s cluster with three
servers over Raft, installed with `litek8s cluster apply`. In front of
them, on the Proxmox host, runs `litek8s lb`, which sends every request to
the first healthy server.

A dev cluster is one server. The HA tests run three servers in one process
and ask each of them directly. Neither one has a load balancer that always
picks the same server, or a person looking at a dashboard. The lab had
both, and in two days it turned up a number that lied, two bugs and two
releases.

## The VM at 89% that used 270 MB

The first report was a screenshot of the Proxmox panel: lk1 at 89.28% of
its memory. Inside the VMs, the picture was different:

| VM | Proxmox shows | `free -m` used | litek8s RSS |
|---|---|---|---|
| lk1 | 894 MiB | 271 MiB | 43 MB |
| lk2 | 1027 MiB | 272 MiB | 45 MB |
| lk3 | 806 MiB | 282 MiB | 49 MB |

lk2 above its own 1024 MiB was the clue. All three VMs had `balloon: 0` in
their config, which removes the virtio-balloon device. Without it the guest
reports nothing, and Proxmox falls back to what the host sees: the RSS of
the QEMU process (920,744 kB for lk1). That counts every page the guest
has ever touched, page cache included, plus QEMU's own overhead. A guest
kernel does not hand pages back, so on a 1 GB VM that number only climbs
toward the ceiling.

The fix was to delete the setting, which brings back the default device:

```bash
qm set 9000 --delete balloon     # the template, so new clones get it
qm set 101 --delete balloon && qm reboot 101   # then 102, then 103
```

With `memory: 1024` and no `balloon` value, the minimum equals the
maximum: nothing is ever taken from the guest, the device only reports.
The device is a hardware change, so each VM needed a reboot. We did one at
a time and waited for its node to be Ready again before the next one. The
cluster never lost quorum. Afterwards Proxmox showed 311, 317 and 315 MB,
with about 700 MB free in each guest.

Not a litek8s bug, then. But it is the first thing to check before blaming
the binary, and it took less than ten minutes.

## `top` that saw one node

The same night, with all three nodes Ready, `kubectl top nodes` showed a
single one. Which one depended on who you asked:

```text
== via lk1          == via lk2          == via lk3
lk1  4m   247Mi     lk2  11m  225Mi     lk3  5m   228Mi
lk2  <unknown>      lk1  <unknown>      lk1  <unknown>
lk3  <unknown>      lk3  <unknown>      lk2  <unknown>
```

PromQL agreed: `count by (node) (node_memory_MemTotal_bytes)` returned one
node. The network was fine: every node's `:10250/metrics/resource`
answered 200 from the other nodes in about 50 ms.

The cause was in how samples travel. Each node's agent pushes its metrics
over its connection to an API server, and that server writes them to its
own local time-series store. The store is not replicated through Raft. In
a cluster where each server also runs pods, each embedded agent connects
to its own server, so each store ends up with exactly one node. Behind the
load balancer, `top` always showed lk1. And every server evaluated the
alert rules on its partial data, so the same alert could fire three times.

That became [issue #75](https://github.com/jairoFernandez/litek8s/issues/75),
and the fix, [#76](https://github.com/jairoFernandez/litek8s/pull/76),
leaves storage per server and fans out the reads:

- A query asks the other servers for matching series over a new internal
  endpoint, `POST /apis/server.litek8s.dev/v1/obs/select`, authenticated
  with the cluster secret, and merges them with its own.
- Object state, which every server collects from the replicated store,
  counts once: peers leave out `job="kube-state-metrics"`.
- Values travel as `f64::to_bits`, so Prometheus staleness markers (NaN)
  survive JSON.
- A server that does not answer within 5 s is left out for 15 s, so one
  dead server does not slow every query.
- Only the leader evaluates alerts. The others forward the alert endpoints
  to it.

CI then found a gap the lab had not. A server joins the cluster a moment
before its observability starts. A query that reached it in that window
got `404 observability is off on this server`, and the server was left out
for 15 s, longer than the test waited.
[#77](https://github.com/jairoFernandez/litek8s/pull/77) tells the two
cases apart: a server that does not answer is still left out, but one that
answers with an error answered fast, so it is asked again on the next
query.

After the upgrade, all three servers gave the same table:

```text
NAME   CPU(cores)   MEMORY(bytes)
lk1    15m          262Mi
lk2    6m           278Mi
lk3    3m           231Mi
```

The issue was opened at 02:19 UTC and the fix merged at 03:18.
[0.2.31](https://github.com/jairoFernandez/litek8s/releases/tag/v0.2.31)
was published at 06:01.

## The UI that saw one node

The next screenshot came from `litek8s ui --context homelab`. Home, under
"workloads · nodes", listed lk1 and nothing else. There was no "cluster
(3)" row.

`top` was fixed, but the UI's Home does not draw from stored samples. It
asks `/litek8s/v1/{cpu,memory,disk}?node=*`, machine reports measured live
on each node. The bug had the same shape:

```text
$ kubectl get --raw '/litek8s/v1/memory?node=*'
via lk1 -> [lk1]    via lk2 -> [lk2]    via lk3 -> [lk3]
via the load balancer, 5 out of 5 -> [lk1]
```

Each server answered with its own machine plus the agents connected to it.
Asking lk1 for `?node=lk2` failed with "not connected".
[Issue #80](https://github.com/jairoFernandez/litek8s/issues/80) and
[#81](https://github.com/jairoFernandez/litek8s/pull/81) did for machine
reports what #76 did for metrics:

- A new internal route, `POST /apis/server.litek8s.dev/v1/machine`. A
  server asks every peer in parallel and merges the answers by node.
- A peer that does not answer becomes an error row for its node. The
  timeouts are 4 s, or 32 s for disk, a little over what a server gives
  its own agents.
- `?node=<name>` reaches a node connected to another server.
- Under HA, a server's machine reports under its member name rather than
  its hostname, as its metrics already did.

The new test asks each of three servers for every node's memory, CPU and
disk. It failed on main with one node per server and passed with the fix.

To try it before a release, we built a static musl binary the way the
release workflow does, in `rust:1.90-alpine`, and deployed it with
`litek8s cluster apply --binary`. Every server now answered with all three
nodes, but in the order the peers happened to answer, which could change
from one request to the next. A second commit sorts the
reports by node name, the same order whichever server answers. The test
now checks that order without sorting the result itself.

## From merge to `brew upgrade`

Release 0.2.32 followed the usual path, and the lab showed how long each
step takes:

| step | what happens |
|---|---|
| "Release 0.2.32" PR | version in `Cargo.toml`, `Cargo.lock` and the changelog; review required |
| tag `v0.2.32` | an annotated tag on the merge commit |
| `release.yml` | tarballs for linux x86_64, linux aarch64 and darwin arm64, an SBOM and `SHA256SUMS`, in a draft release |
| publish | the draft becomes Latest |
| `footprint.yml` | re-measures litek8s against k3s minimal in 2 vCPU / 1 GiB KVM guests: 28 min |
| Homebrew tap | updates every 3 hours, or dispatched by hand when footprint finishes |

The release was published at 23:34 UTC, footprint finished at 00:02, and
the tap was dispatched at 00:03. On the lab:

```bash
litek8s cluster apply -f cluster.yaml --release v0.2.32
```

`cluster apply` points the kubeconfig context at the first server, so the
last step was to point it back at the load balancer. After that, `top`
gave the same three lines through the load balancer and through each
server, and the UI's endpoints listed `lk1 lk2 lk3` for memory, CPU and
disk.

## The pattern

Both bugs had one cause. Raft replicates the store, but a server also
keeps state that is its own: the samples its agents push, the agents
connected to it, the machine it runs on. Whatever reads that state has to
ask the other servers, or it answers for a third of the cluster. Tests
that ask each server directly pass anyway. A load balancer that always
picks the same server does not.

Some reads are still local. Per [#76](https://github.com/jairoFernandez/litek8s/pull/76),
the Prometheus `series` and `labels` endpoints, which Grafana uses for
variable queries, answer from the server's own store. The
[HA docs](/docs/ha/) list what is relayed and what is not.

What we take from these two days:

- **Check the panel before the binary.** A host's view of a VM's memory
  is not the guest's.
- **Put a load balancer in front of the test cluster.** "Which server
  answered" is a variable worth testing.
- **Every per-server store needs a fan-out, or a note in the docs.**
- **A home lab finds what CI does not.** It runs all night, nobody restarts
  it, and somebody looks at it.

The lab had one more thing to show. Part 4 starts with a temperature alert
at midnight.
