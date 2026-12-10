---
title: "A key for every pair: post-quantum WireGuard between nodes"
description: "Pod traffic between litek8s nodes now mixes a preshared key into every WireGuard handshake, so recordings of it stay secret against quantum computers."
date: 2026-12-10
tags: [security, wireguard, post-quantum, networking]
docs: [networking, multi-node, ha]
series: post-quantum
translation: es/una-clave-por-cada-par
---

The [first part](/blog/recorded-today-read-tomorrow/) made every TLS
connection of a litek8s cluster use a post-quantum hybrid key exchange.
That protects the API and the agents. It does not protect the traffic
between pods on different nodes, which goes over a WireGuard overlay and
does not use TLS at all.

That traffic is often the most exposed. A home node talking to a cloud node
sends it over the Internet, as UDP, to anyone on the path. WireGuard's
handshake is Noise IK with Curve25519, so a recording of it is exactly what
a future quantum computer could decrypt.
[#59](https://github.com/jairoFernandez/litek8s/pull/59) closes that gap.

## WireGuard already has the slot

WireGuard was designed with this in mind. Besides the two Curve25519 key
pairs, each peer can have a 32-byte **preshared key**, which is mixed into
the handshake's key derivation. With a secret preshared key, breaking
Curve25519 is no longer enough to recover the session keys. The WireGuard
paper calls it out as the way to add post-quantum resistance.

The hard part is not setting the key: it is getting the same secret to both
ends without sending it over something a quantum computer can break.
Rosenpass solves this with a post-quantum key exchange of its own, run by a
separate daemon. litek8s does not need one, because it already has a
post-quantum channel to every node: the agent connection from part one.

## One key per pair, derived

The server computes the key for a pair of nodes; it does not store it:

```
psk(a, b) = seed("wireguard-psk/" + lower(key_a, key_b) + "/" + higher(key_a, key_b))
```

`seed` hashes the purpose together with the cluster's ServiceAccount
signing key, the same secret that already derives the client CA. Sorting
the two WireGuard public keys makes the result symmetric. Deriving the key
instead of generating and storing it has three useful properties:

- **Both sides agree.** Node *a* asking about *b*, and *b* asking about
  *a*, get the same key.
- **Every server agrees.** HA servers share the signing key (a joining
  server receives it), so agents connected to different servers still get
  the same key for their pair. There is nothing to replicate through Raft.
- **Every pair is different.** The key depends on both public keys. A node
  that rejoins with a new WireGuard key gets new preshared keys with it.

The key goes to the agent in the peer list the server already pushes
(`NodePeer.presharedKey`), over the agent connection. The agent sets it
over netlink with `WGPEER_A_PRESHARED_KEY`. The list is also saved on disk,
so a restarted agent can restore the mesh before it reaches the server.
That file now holds secrets, so it is written `0600`.

## The rule that matters: both or neither

A preshared key on one side of a pair and not the other breaks that pair:
the two ends derive different keys and every handshake fails. During a
rolling upgrade, that is exactly what would happen between an upgraded
node and one that is not upgraded yet.

So the key is opt-in per node and only used when both nodes opt in:

1. An agent that understands preshared keys says so in its `Hello`, with
   the feature `wireguard-psk`.
2. On every connection the server sets the Node's
   `litek8s.dev/wireguard-psk` annotation to match. If an older agent
   replaces a newer one, the server removes the annotation.
3. A pair gets a key only when **both** Nodes carry the annotation.
   Otherwise the agent sets 32 zero bytes, which is how the kernel is told
   there is no key.

Changing the annotation changes the Node, and a changed Node already makes
the server push new peer lists to every agent. Both ends of a pair switch
within moments of each other, and the switch does not cut traffic:
changing a peer's preshared key leaves its current session running, and
the new key is used from the next handshake, which WireGuard does every two
minutes while traffic flows.

You can see which nodes take a key with:

```sh
kubectl get nodes -o custom-columns='NAME:.metadata.name,PSK:.metadata.annotations.litek8s\.dev/wireguard-psk'
```

## Relays

Nodes behind two NATs that cannot reach each other
[go through a relay](/blog/home-lab-across-nats/). Traffic from *a* to *b*
then crosses two WireGuard hops, *a* → relay and relay → *b*. Each hop is a
pair of its own, with its own key. The relay decrypts and re-encrypts, as
before; it just does so with post-quantum-resistant sessions on both
sides.

## How it was checked

Unit tests cover each layer. The netlink message carries the key, or zeros
when there is none. A malformed key becomes no key. A key change updates
only that peer and keeps the endpoint WireGuard learned. A test of the real
agent protocol connects agents with and without the feature and checks
four things:

- only pairs where both nodes take a key get one;
- both sides see the same key, and each pair has its own;
- the key survives a reconnection;
- when an agent without the feature replaces a node's agent, both ends of
  its pairs drop the key.

Then on real kernels: a three-node dev cluster with the VM guest built from
the branch. All three Nodes carry `wireguard-psk=true`, and every agent
reports all six directions of the three pairs as `direct`, with 1 to 2 ms
round trips measured over the overlay. Mismatched keys would leave the
handshakes failing and the peers `unreachable`.

## What it does not do

- **Rotate.** The keys come from the cluster's signing key. If that key
  leaks some day, and someone also has a quantum computer and old
  recordings, those recordings can be read. That signing key already mints
  every ServiceAccount token, so it is the cluster's root secret either
  way. Rotation can come later if the threat model needs it.
- **Hide anything from the server.** The server can compute every pair's
  key. It is already trusted with everything in the cluster, so this adds
  nothing an attacker could not get from it already.

With both parts, a recording of a litek8s cluster's traffic, whether API
calls, agent connections, Raft or pod traffic between nodes, stays secret
even after Curve25519 and P-256 fall.
