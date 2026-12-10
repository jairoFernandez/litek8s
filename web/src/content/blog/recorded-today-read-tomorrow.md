---
title: "Recorded today, read tomorrow: post-quantum TLS in litek8s"
description: "Every TLS connection of a litek8s cluster now uses the hybrid X25519MLKEM768 key exchange, so traffic recorded today stays secret against quantum computers."
date: 2026-12-10
tags: [security, tls, post-quantum, kubernetes]
docs: [auth, ha, multi-node]
series: post-quantum
translation: es/grabado-hoy-leido-manana
---

Nobody can break today's public-key cryptography with a quantum computer
yet. That does not mean the problem can wait. Someone who records your
traffic today can store it and decrypt it once such a computer exists. It
is called **harvest now, decrypt later**, and for anything that has to stay
secret for years, it is the threat that matters now.

A Kubernetes cluster sends a lot of long-lived secrets over the network.
A node's join token, its node password, ServiceAccount tokens, and every
Secret that a client reads or a Raft follower replicates all travel inside
TLS. Until [#58](https://github.com/jairoFernandez/litek8s/pull/58), every
one of those connections agreed on its keys with X25519 or P-256 alone.

## Key exchange first, signatures later

TLS uses public-key cryptography for two different jobs, and a quantum
computer threatens them on different schedules.

- **Key exchange** (X25519, P-256) agrees on the keys that encrypt the
  session. If it is broken later, every recording of that session can be
  read. This is the harvest-now problem, and it is urgent.
- **Signatures** (ECDSA and Ed25519 certificates, ES256 tokens) prove who
  is talking. Breaking them later does not help with old recordings:
  someone would need a quantum computer *during* the handshake to fake an
  identity. That can wait until the ecosystem supports post-quantum
  certificates.

So the first step is the key exchange, and it only changes one side of the
connection: the server.

## X25519MLKEM768

The standard answer is **X25519MLKEM768**. It is a hybrid: the client sends
an X25519 share and an ML-KEM-768 encapsulation key (ML-KEM is the lattice
KEM NIST standardised as FIPS 203), and the session key is derived from
both secrets. To read the session, an attacker has to break **both** the
classical and the post-quantum part. A flaw found in the young algorithm
does not make it weaker than what we had.

It is also what everyone else is moving to. Browsers and CDNs use it by
default. Go has offered it by default since 1.24, so kubectl 1.33,
client-go, Helm and Argo CD already send it. They were only waiting for a
server that would accept it.

## What changed

litek8s used rustls with the `ring` crypto provider, and `ring` has no
ML-KEM. #58 switches the whole TLS stack to **aws-lc-rs**: rustls,
tokio-rustls, rcgen, and the JWT code that called `ring` directly. rustls
is built with `prefer-post-quantum`, so X25519MLKEM768 comes first in every
config litek8s builds, server or client. `ring` is no longer a dependency.

That covers every TLS connection in a cluster:

| connection | client | result |
|---|---|---|
| kubectl, Helm, Argo CD → API server | Go 1.24+ | X25519MLKEM768 |
| node agent → server (join, agent connection) | litek8s | X25519MLKEM768 |
| Raft between HA servers | litek8s | X25519MLKEM768 |
| busybox `wget` in an init container | busybox | X25519, as before |

## The trap in the busybox workaround

The last row needed a fix of its own. busybox's TLS client lists P-256
first, and its P-256 code on x86_64 sends invalid key shares. rustls picks
the **first group in the client's list** that the server supports, so a
busybox client failed the handshake. The old fix was a second server
config with X25519 as its only group, used for any client that offered
X25519.

Every Go client offers X25519 too, so after the provider switch, kubectl
would have gone to that X25519-only config and stayed classical. Nothing
would have failed; the hybrid would simply never have been chosen. The
fix: that config now offers `[X25519MLKEM768, X25519]`. A client that lists
the hybrid first (Go, litek8s) gets the hybrid. busybox, which never offers
it, still gets X25519.

A test fixes the behaviour in place: a client listing the groups the way Go
does must get X25519MLKEM768, a busybox-like client must get X25519, and a
P-256-only client must get P-256.

## Checking it yourself

kubectl does not print the group it negotiated, but a few lines of Go do,
with the same defaults kubectl uses (put it in a module with `go 1.24` or
later in its `go.mod`):

```go
package main

import (
	"crypto/tls"
	"fmt"
	"os"
)

func main() {
	c, err := tls.Dial("tcp", os.Args[1], &tls.Config{InsecureSkipVerify: true})
	if err != nil {
		panic(err)
	}
	defer c.Close()
	s := c.ConnectionState()
	fmt.Println(tls.VersionName(s.Version), s.CurveID)
}
```

Against a server from main it prints `TLS 1.3 X25519MLKEM768`. With
`GODEBUG=tlsmlkem=0` it falls back to `TLS 1.3 X25519`, which is what every
connection used before.

## Upgrading

The keys a server already has were made by `ring`: the ServiceAccount
signing key (`sa.key`) and the serving and client CA keys (`tls.json`).
They are standard PKCS#8, and aws-lc-rs loads them unchanged. Signatures
also verify in both directions: a token signed by an upgraded server is
accepted by one that is not upgraded yet, and the reverse. So an HA control
plane can be upgraded one server at a time, as usual.

The cost is a C dependency. aws-lc-rs builds AWS-LC, so a C compiler is
needed, but `ring` already needed one, and the static musl release build on
Alpine compiles it with the toolchain it already installs.

## What is still classical

- **Signatures.** Certificates and tokens stay ECDSA and Ed25519 until the
  clients that have to accept them support ML-DSA. As explained above,
  that does not expose old recordings.
- **The overlay between nodes.** Pod-to-pod traffic between nodes goes
  over WireGuard, not TLS, and WireGuard's handshake is Curve25519. That
  is the [next part](/blog/a-key-for-every-pair/), and it depends on this
  one: the overlay's new keys travel over these connections.
- **SSH.** `litek8s install --ssh` uses your own OpenSSH. Versions 9.0 and
  later already negotiate a post-quantum hybrid key exchange by default,
  as long as both ends are that recent.
