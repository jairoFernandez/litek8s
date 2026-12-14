---
title: "A number with no owner: measuring the footprint in CI"
description: "Someone asked if the 23 MiB control plane still held. We could not answer: the benchmark had quietly broken. What it took to measure again, and what grew."
date: 2026-12-13
tags: [benchmarks, ci, memory, k3s, build in public]
docs: [numbers, contributing]
translation: es/una-cifra-sin-dueno
---

Someone opened an issue about snapshot plug-ins and runtimes, and at the
end asked something simpler: **are those memory numbers still true?**

Fair question. The README said the control plane idles at 23 MiB. That came
from `bench/run.sh`, run by hand on one machine, on the **v0.2.1** release
binary. By the time the question arrived we were on 0.2.29 — twenty-eight
releases later, with an HA control plane, built-in observability, an
overlay that relays across NATs and an MCP server all landed since.

The honest answer was: *we don't know*. A number published on a landing
page, with no date and nothing that re-checks it, is a claim with no owner.

## The benchmark had already stopped working

The first fix was a GitHub Actions workflow,
[`footprint.yml`](https://github.com/jairoFernandez/litek8s/blob/main/.github/workflows/footprint.yml):
on every published release (plus weekly, plus on demand) it boots two fresh
Ubuntu guests of 2 vCPU and 1 GiB under qemu+KVM, installs litek8s in one
and a minimal k3s in the other, and watches them idle.

Its first run failed:

```text
urllib.error.HTTPError: HTTP Error 401: Unauthorized
```

`bench/node/probe.py` — the harness that creates a Deployment and times the
first Ready pod — talked to the API server with no credentials at all.
That was fine when it was written. **0.2.12 turned on authentication and
RBAC**, so an anonymous request now reaches `/healthz`, `/livez`,
`/readyz`, `/version` and `/cacerts`, and nothing else.

Which means the benchmark had been unable to measure *any* release from
0.2.12 on, and nobody noticed, because nobody had run it against one. The
fix is four lines: read the cluster's join token from its data directory
and send it as a bearer token, so the secret never reaches a command line.

```python
TOKEN_FILE = os.environ.get("LITEK8S_TOKEN_FILE", "/var/lib/litek8s/apiserver/join-token")
...
if token:
    headers["Authorization"] = "Bearer " + token
```

`bench/report.py` learned something too: a phase that dies mid-write leaves
a half-written JSON file, and the report used to crash on it instead of
printing what the other phases measured.

## What it measures now

Release 0.2.29 against k3s v1.37.3+k3s1 with
`--disable=traefik,servicelb,metrics-server,local-storage`, 60 s to settle
and a 300 s window, PSS for memory:

| | **litek8s 0.2.29** | k3s minimal | v0.2.1 (published) |
|---|---|---|---|
| Whole orchestrator, idle, no workloads | **28.4 MiB** | 637.5 MiB | 23.2 / 567 |
| Whole orchestrator, 5 nginx pods | **40.1 MiB** | 594.1 MiB | 33.5 / 579 |
| Idle CPU, no workloads | **0.09 %** | 2.94 % | 0.07 / 1.61 |
| Apply → first Ready pod (median of 5) | **0.08 s** | 0.67 s | 0.08 / 0.76 |
| Disk after install | **55.8 MiB** | 685.5 MiB | 47 / 438 |
| Control-plane `write()`, 5-pod window | **38 KiB/min** | 2,010 KiB/min | — |

So the headline moves from 23 MiB to **28.4 MiB**, and from 24× smaller
than k3s to **22×**. Every published figure — README, docs, the site, the
`/docs/numbers/` page — now says 28.

## The explanation we liked, and why it was wrong

The convenient story wrote itself: v0.2.1 had neither authentication nor
RBAC, so the old number was cheap because it did less work. Of course
checking tokens and evaluating policy costs memory.

It does not. The same run with `--authorization-mode=AlwaysAllow`:

| | idle | 5 nginx |
|---|---|---|
| RBAC (default) | 28.4 MiB | 40.1 MiB |
| AlwaysAllow | 28.3 MiB | 40.1 MiB |

A tenth of a mebibyte, which is noise. (And it does not isolate TLS: the
server sets that up in either mode.) The growth is the boring kind —
features that landed since, and the binary itself going from 38.3 to
45.4 MiB. PSS counts the code pages a process has actually touched, so a
bigger binary moves the number on its own, before a single new allocation.

Worth saying plainly because the wrong version of this was already written
down, in a pull request description, before the A/B run came back. A
hypothesis that flatters you is exactly the one to go measure.

**k3s grew too**: 567 → 637.5 MiB idle between v1.36.5 and v1.37.3. The
ratio moved less than either number did, which is its own small lesson
about ratios.

## Caveats, kept where the numbers are

One round per cell, where the v0.2.1 table pooled three rounds of six
samples. A verification run with 120 s windows put the control plane at
28.2 MiB against this run's 28.4, so memory is stable at one round; the CPU
averages are what wants more. The runs are 2 vCPU GitHub runners under
nested virtualization, not quiet hardware.

All of it, with the raw artifacts, lives in
[bench/RESULTS.md](https://github.com/jairoFernandez/litek8s/blob/main/bench/RESULTS.md)
next to the numbers it qualifies, rather than in a footnote on a landing
page.

## 24 minutes of deliberate waiting

The workflow takes about 27 minutes, and the first instinct was that
something was slow. The timeline says otherwise: four measurement windows
of 60 s settle + 300 s observation are 24 min 08 s of it, 88 %. Two VM
boots, two installs, ten time-to-ready runs and ten deployments are the
other 3 min 22 s.

There is nothing to optimise there. Measuring an idle process means waiting
while it is idle.

```bash
gh workflow run footprint -f litek8s=latest -f idle-seconds=300
```

## The other thing that came out of those issues

The same week, a second stranger reported that `imagePullPolicy: Always`
was ignored after the first pull: litek8s saw the image in its store and
never asked the registry again, so a moved tag never moved. The one-line
cause was a cache check that answered before it consulted the policy; the
interesting part was that the obvious fix deadlocks, because the pull
itself re-enters the check and the container never leaves
`ContainerCreating`. It needed a per-attempt guard, and three tests that
fail without it — including one that times out if the guard is removed.

Two strangers, one week: one found a bug, one found out that we were
quoting a number we could no longer reproduce. The second is the kind of
issue that is easy to answer with a sentence and a link. It was worth more
than that.
