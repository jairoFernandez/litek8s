---
title: "The ThinkPad that overheated at midnight: a Raft server with no leader and a wait that did not wait"
description: "At 00:34 an 85 °C alert came in. A litek8s server left without a leader spun a core at 100% on a 200 ms wait that returned at once."
date: 2026-12-23T13:00:00Z
tags: [homelab, ha, raft, debugging, rust, tokio]
docs: [ha, multi-node]
translation: es/la-thinkpad-que-se-calento-a-medianoche
series: homelab
---

At 00:34 the phone buzzed. A Telegram message from the home lab:

```
High temperature: 85 °C: the CPU has been above 85 °C for 3 min.
Check that the ThinkPad's vents are not covered and that it sits
on a hard surface.
```

The ThinkPad was where it always is, on the desk, lid closed, doing
nothing. Three minutes later the lid opened, the power key was pressed and
it shut down cleanly. Finding out what had heated it was a job for the
morning.

A clue: half an hour earlier, at 00:00, the lab's other machine had powered
off, as it does every night.

## The setup

For anyone joining the series here: two old laptops running Proxmox, and a
replicated litek8s control plane in three VMs.

| host | what it is | VMs |
|---|---|---|
| `pve` | 2012 MacBook Pro, off at 00:00, on at 07:00 | lk1, lk2 |
| `pve2` | ThinkPad Yoga 12, on 24/7 | lk3 |

lk1, lk2 and lk3 are the cluster's three servers, with Raft between them,
1 vCPU and 1 GB each. Two of the three live on the Mac. That will matter.

## What the records say

Proxmox keeps a per-minute history of every VM's CPU. For lk3 it left no
doubt:

| time | host CPU | lk3 CPU | load |
|---|---|---|---|
| 23:59 | 0.9% | 1.2% | 0.09 |
| 00:00 | 0.9% | 1.2% | 0.06 |
| 00:01 | 16.6% | 63.4% | 0.29 |
| 00:02 | 25.8% | **100.1%** | 0.74 |
| … | 25.8% | 100.1% | 1.00 |
| 00:37 | 25.8% | 100.1% | 1.00 |

The host has 4 threads. One vCPU at 100% is a quarter of the machine, and
this i7-5600U, at 76–87 °C almost idle, has no headroom for it. It reached
85 °C in 33 minutes.

The ThinkPad's journal, at 00:00:27:

```
corosync[1044]: [CFG   ] Node 1 was shut down by sysadmin
corosync[1044]: [QUORUM] This node is within the non-primary component
                         and will NOT provide any services.
```

Proxmox losing quorum is expected: the Mac has 2 votes, the ThinkPad 1. The
interesting part was inside lk3, now alone.

## A quiet log and a full CPU

litek8s's log on lk3 was almost boring. 2622 lines in 37 minutes, nearly
all alike:

```
raft: ERROR while requesting vote error=Unreachable node: failed to
      connect to 192.168.0.142:6444: Host is unreachable
apiserver: lease of node lk3: the write to leases.coordination.k8s.io
      "lk3" may not have been applied: timed out: no leader (504)
```

A vote request per peer every ~2 seconds and a failed lease renewal now and
then. That does not fill a core. Something was spinning without writing
anything.

## Reproducing it without turning anything off

There was no need to wait for midnight: cutting lk3 off its peers was
enough. The VMs have neither `iptables` nor `nft`, but they have
`ip route`:

```bash
# undo it by itself in 150 s, whatever happens to the session
sudo systemd-run --on-active=150 --unit=undo-isolation \
  sh -c "ip route del unreachable 192.168.0.141; ip route del unreachable 192.168.0.142"
sudo ip route add unreachable 192.168.0.141
sudo ip route add unreachable 192.168.0.142
```

lk1 and lk2 keep quorum between them, so the cluster keeps working
meanwhile. Twenty seconds later:

```
%Cpu(s):100.0 us,  0.0 sy,  0.0 ni,  0.0 id
    PID USER   %CPU  %MEM     TIME+ COMMAND
    652 root   99.9   4.3   0:09.73 litek8s
```

`top -H` shows which thread:

```
    PID  %CPU     TIME+ COMMAND
    720  99.9   0:28.67 tokio-rt-worker
    662   0.0   0:00.04 raft-log-flush
    663   0.0   0:00.41 raft
```

Not Raft. Raft runs on its own runtime, on threads named `raft`, and those
were idle. The spinning one was a worker of the main runtime, the one that
serves the API.

## The wait that did not wait

When a litek8s server gets a write and knows no leader, it waits for one.
The code did this in three places:

```rust
let mut m = self.raft.metrics();
let _ = tokio::time::timeout(Duration::from_millis(200), m.changed()).await;
```

The idea: wait up to 200 ms for Raft's state to change (an election ending,
say) and look again. Reasonable. It waits for nothing.

`Raft::metrics()` in openraft 0.9 returns this:

```rust
pub fn metrics(&self) -> watch::Receiver<RaftMetrics<...>> {
    self.inner.rx_metrics.clone()
}
```

A `tokio::sync::watch::Receiver` remembers the version of the last value it
saw, and `changed()` returns as soon as there is a newer one. A clone
inherits that version. The receiver openraft keeps never marks anything
seen, so its version is the initial value's. Every clone is born behind,
and its `changed()` returns at once, every time.

So the loop went: a leader? no. Wait up to 200 ms… back already. A leader?
no. Up to the write's deadline, 15 seconds. Linearizable reads had the same
pattern, with 10 seconds. And as the server renews its node's lease every
few seconds, there was always a new write spinning when the last one gave
up.

On a healthy cluster you never see it: there is almost always a leader and
the loop leaves on its first pass. It only shows when a server goes without
a leader for a while. For instance, when the machine the other two live on
powers off every night.

## The fix

Mark the current state seen before waiting:

```rust
/// Wait until Raft's state changes (an election ends, a leader is
/// heard) or `max` passes. `Raft::metrics()` clones a receiver openraft
/// never marks as seen, so its `changed()` returns at once: without
/// marking the current state seen first, a loop waiting for a leader
/// spins a core.
pub async fn raft_changed(&self, max: Duration) {
    let mut m = self.raft.metrics();
    m.borrow_and_update();
    let _ = tokio::time::timeout(max, m.changed()).await;
}
```

The three places (proposing a write, getting the read index, forwarding
writes to the leader) now use it. The other loops that waited on
`raft.metrics()` already called `borrow_and_update()`. That is why they
worked, and why nobody looked twice at these three.

The test does what midnight did: a three-server cluster in one process,
kill the two that are not the leader, send a write and a read through the
survivor and measure the process's CPU time over 5 seconds with
`getrusage`:

```rust
assert!(cpu < wall / 4, "{} alone used {cpu:?} of CPU in {wall:?}", alone.name);
```

Without the fix it fails:

```
s2 alone used 8.991976s of CPU in 5.000503584s
```

Nearly 9 seconds of CPU in 5: two cores spinning, one for the write and one
for the read. With the fix it passes.

And in the home lab, with the fixed binary on lk3 and the same isolation
test:

| lk3 without its peers | litek8s CPU time |
|---|---|
| 0.2.32 | ~100 s in 100 s (a whole core) |
| with the fix | 0.4 s in 150 s |

Three minutes in the isolation undid itself, lk3 found the leader and went
back to serving without a restart.

Issue [#83](https://github.com/jairoFernandez/litek8s/issues/83), fix in
[#84](https://github.com/jairoFernandez/litek8s/pull/84), released in
[0.2.33](https://github.com/jairoFernandez/litek8s/releases/tag/v0.2.33).

## What a litek8s server does without a leader

The bug was in the wait, not the strategy, which is worth telling. litek8s
prefers consistency to availability. A lone server never makes itself
leader: if it did, the two halves of a split cluster could accept different
writes (split-brain).

| what | without a leader |
|---|---|
| elections | stands as a candidate every ~2 s; needs 2 of 3 votes and has only its own |
| writes | waits up to 15 s for a leader, then answers 503/504; clients retry |
| ordinary reads | must confirm with the leader there are no newer writes; fail after 10 s with 503 |
| reads with `resourceVersion` | served from the local store, possibly behind |
| load balancer | the server stops being ready and `litek8s lb --https-check` takes it out |
| controllers | run only on the leader, so they stop: nobody marks nodes `NotReady` |

At 07:00, when the Mac comes back, there is an election, a leader appears,
lk3 catches up from the log and everything carries on. That is how it
should be. The one thing that should not happen was burning a core while
waiting.

## What the setup taught us

The bug is litek8s's, but the topology brought it out. With two of the
three servers on one machine, turning that machine off leaves the third in
the minority every night. The cluster cannot take writes in the small
hours, bug or no bug.

If one of the Mac's VMs lived on the ThinkPad, two of three servers would
keep quorum when the Mac goes off, and the cluster would keep working at
night. The load balancer would not: it lives on the Mac too. That is the
home lab's next decision.

And a note for anyone writing Rust with tokio: when a `watch::Receiver`
comes from another library, you do not know what version it carries.
Before waiting for a change, `borrow_and_update()`.
