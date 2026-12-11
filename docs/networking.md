# Networking across nodes

Pods on different nodes talk over a kernel WireGuard mesh that litek8s sets
up itself: every node gets a `/24` of the cluster CIDR (`10.42.0.0/16` by
default) and one `litek8s-wg` interface, with every other node as a peer
whose allowed IPs are that node's pod CIDR. Pod addresses are never
masqueraded between nodes, so a pod sees the real address of the pod
talking to it, and Services DNAT straight to pods on other nodes.

Home machines are usually behind NAT, and a cheap cloud VM often has only a
private address of its own. litek8s handles that without a VPN in front:

- every peer has a 25 s keepalive, so a node that nobody can reach still
  works: it sends first, and WireGuard learns where its packets come from;
- endpoints seen from other nodes are offered as extra endpoints to try, so
  a home whose router forwards the WireGuard port, or maps it the same for
  every destination, is reached directly by the other nodes;
- a pair of nodes with no direct path at all goes through a **relay**, a
  node both of them reach.

```mermaid
flowchart LR
    subgraph cloud["cloud VM · public address"]
        s["server<br/>relay"]
    end
    subgraph home1["home 1 · NAT"]
        a["node a"]
    end
    subgraph home2["home 2 · NAT"]
        b["node b"]
    end
    a -->|"WireGuard, keepalive"| s
    b -->|"WireGuard, keepalive"| s
    a <-.->|"direct when the NATs let it through,<br/>else a ⇄ s ⇄ b"| b
```

## Relays

By default the servers relay (nodes with the
`node-role.kubernetes.io/control-plane` label, which `litek8s apiserver`'s
own node has). Label other nodes to relay as well, or to keep a server out:

```bash
kubectl label node my-cloud-vm litek8s.dev/relay=true
kubectl label node my-server litek8s.dev/relay=false
```

The data path stays in the kernel. When `a` and `b` have no direct path and
relay `s` reaches both:

- on `a`, the peer `s` gets `b`'s pod CIDR in its allowed IPs (and `b`'s own
  entry none), the same on `b` for `a`;
- `s` decrypts, its routing table sends the packet back into `litek8s-wg`,
  and WireGuard encrypts it towards the other node.

Each relay forwards only between WireGuard peers and only between pod
addresses (`LITEK8S-OVERLAY` filter chain: `-i litek8s-wg -o litek8s-wg -s
<cluster CIDR> -d <cluster CIDR> -j ACCEPT`, everything else from the
overlay back into it dropped; nodes that do not relay drop it all). The
peers are the cluster's nodes, which joined with the token, and WireGuard
accepts from each only its own pod addresses (or, through a relay, those of
the nodes behind it), so the relay is no open forwarder.

A pair's relay is the same seen from both sides (replies have to come back
the way the traffic went, or WireGuard drops them): among the relays both
sides reach, the one with the lowest round trip a → relay → b. Each agent
reports the round trip to every peer it reaches directly (the pings below,
smoothed, in steps of about a quarter: 1, 2, 3, 4, 5, 6, 8, 10, 13, 16, 20,
25, 32, 40, 50, 63, 79, 100 ms...), each link counting the mean of what its
two ends report. A pair keeps its relay while that path is at most 25 %
slower than the best one plus 2 ms, so it does not flap between two close
relays; a relay that stops qualifying is left at once. Relays not measured
yet (agents of earlier versions) are used only when none is: then by
rendezvous hashing, so pairs spread over relays and stay put when another
relay is added.

## How a node finds out

Every agent watches its peers every 10 s, and sends each peer it routes
directly one small UDP datagram over WireGuard (to the peer's overlay
address, port 9): WireGuard answers a data packet with a keepalive within
10 s, so a working path carries traffic both ways (keepalives alone end up
one-sided: a received packet postpones the other side's).

| state | meaning |
|---|---|
| `direct` | routed directly: something arrived in the last 40 s over a session younger than 180 s; relayed: a handshake completed on the direct entry since the pair was relayed |
| `unreachable` | watched for 40 s without that |
| `unknown` | watched for less than 40 s (just started, or the route just changed); the last known state is kept |

It reports that to the server, which keeps it in the Node object (so every
server of an HA control plane computes the same routes from the same
objects) and computes the routes:

- a pair is relayed only when one side reports the other `unreachable`:
  pairs that work directly are never relayed;
- it goes back to direct when neither side does any more. The direct entry
  stays configured while relayed, without allowed IPs, so its keepalives
  keep probing the path;
- with no relay reached by both sides, the pair stays on its direct entry
  (`unreachable` in the routes).

While a peer is silent, its agent tries the next of its known endpoints
every 20 s: the one it announces, those other nodes see it at (where its
packets come from, behind its NAT), and, for a server, the address the
agent dials the API server at. A peer that gets through keeps the endpoint
WireGuard learned from its packets.

That reaches a node behind NAT whenever its router lets packets from other
nodes in: a port forward of UDP 51820, a full-cone mapping, the same LAN.
Between two NATs that do not, there is no hole punching to rely on: Linux
routers, for one, give a flow a new port when an unanswered packet from the
other side got there first, so neither side ever sees the port it sends to
answer. Such a pair is relayed, which costs the relay's bandwidth (on a
cloud VM, its egress); forward the port on one of the routers to make it
direct.

Changes go to the kernel peer by peer (no device-wide replace), so routing
one pair differently never resets the other sessions.

## Seeing it

Annotations on each Node:

| annotation | written by | content |
|---|---|---|
| `litek8s.dev/wireguard-public-key`, `litek8s.dev/wireguard-endpoint` | the agent, at join | its key and the endpoint it announces |
| `litek8s.dev/wireguard-peers` | the server, from the agent's reports | peer → `{"state": "direct", "endpoint": "203.0.113.7:51820"}` |
| `litek8s.dev/wireguard-routes` | the server | peer → `direct`, `via <relay>` or `unreachable` |

```bash
kubectl get node home-a -o jsonpath='{.metadata.annotations.litek8s\.dev/wireguard-routes}'
# {"cloud":"direct","home-b":"via cloud"}
litek8s tree
# ├─ nodes
# │  ├─ Node cloud   Ready, 3 pods, pods 10.42.0.0/24
# │  ├─ Node home-a  Ready, 2 pods, pods 10.42.1.0/24, overlay: home-b via cloud
```

Metrics, in the built-in observability ([observability.md](observability.md)),
per node:

| series | |
|---|---|
| `litek8s_overlay_peer_receive_bytes_total{peer}`, `..._transmit_bytes_total{peer}` | WireGuard's counters per peer |
| `litek8s_overlay_peer_last_handshake_age_seconds{peer}` | |
| `litek8s_overlay_peer_direct{peer}` | 1 direct, 0 unreachable |
| `litek8s_overlay_peer_relayed{peer,via}` | 1 when reached through `via` |
| `litek8s_overlay_relayed_bytes_total` | on relays: bytes forwarded for others |
| `litek8s_overlay_peer_rtt_seconds{peer,via}` | round trip of the last ping to the peer over the overlay (`via` set when relayed); absent when unanswered |
| `litek8s_overlay_peer_pings_lost_total{peer}` | pings to the peer never answered |

```bash
litek8s query 'rate(litek8s_overlay_relayed_bytes_total[5m])'
litek8s query 'litek8s_overlay_peer_relayed == 1'
litek8s query 'avg_over_time(litek8s_overlay_peer_rtt_seconds[5m])'
litek8s query 'rate(litek8s_overlay_peer_pings_lost_total[5m]) * 10'   # share of pings lost
```

Round trips: every node answers pings on its overlay address (UDP port 7)
and pings every other node's once every 10 s from there, so pings take the
path pods' traffic takes, through the relay when a pair is relayed. A pong
not back by the next round counts as lost. Only the cluster CIDR is
answered, with a packet the size of the ping. Nodes on a version without it
do not answer: their peers count every ping as lost.

## A cloud VM with a public IP

A cloud VM's own address is private (the public one is 1:1 NAT). Give it
with `--node-external-ip`: it becomes the WireGuard endpoint the node
announces and the Node's `ExternalIP`.

```bash
litek8s install server --node-external-ip 203.0.113.7       # or: litek8s apiserver ... --node-external-ip
litek8s install agent --join https://203.0.113.7:6443 --token ... --node-external-ip 198.51.100.4
```

Without it, agents still try the address they dial the server at for the
server's node, and the server learns every agent's public endpoint from its
packets. Open UDP 51820 (`--wireguard-port`) in the VM's security group.

## The API under other names

The API server's certificate is valid for `kubernetes.default.svc` and the
other in-cluster names, `localhost`, `127.0.0.1` and the machine's hostname.
The kubeconfigs litek8s writes connect to any address with
`tls-server-name: kubernetes.default.svc`, and Argo CD's cluster secrets
can do the same (`tlsClientConfig.serverName`). Clients that cannot
(Vault's Kubernetes auth, which calls TokenReview; a tunnel or load
balancer's DNS name) need the name in the certificate: give it with
`--tls-san`, repeatable or comma-separated, DNS names (`*.` allowed as the
first label) or IP addresses.

```bash
litek8s install server --tls-san k8s.example.com,203.0.113.7   # or: litek8s apiserver ... --tls-san ...
```

The certificate is issued again by the same CA when the names change, at
the next start: joined nodes, kubeconfigs and the join token keep working.
Each HA server has its own certificate, so behind a load balancer give
every server the same names. A cluster made by a litek8s without `--tls-san` did
not keep its CA's key and cannot be given more names; its server logs that
`--tls-san` was not applied.

## LoadBalancer Services on servers and nodes

A LoadBalancer Service's status points at a node's `InternalIP`, and every
server and node listens on the Service's own ports (TCP), not only on its
NodePorts, like k3s's servicelb: an ingress controller's Service on 80 and
443 answers on every machine's 80 and 443, so a DNS record or the
`ExternalIP` of any node reaches it. Open those ports in the VM's security
group. A port the machine already uses (sshd's 22, the API's 6443) stays
with its owner and the node agent logs it; the NodePort still answers, and
the port is tried again whenever the Services change. Two Services on one
port: the first by namespace and name gets it. `--disable-loadbalancer-ports`
on `apiserver` and `agent` keeps only the NodePorts (k3s's
`--disable=servicelb`). Dev clusters publish both on the host's loopback
instead ([dev.md](dev.md)).

A server with LoadBalancer ports leaves 443 to them: its API server opens no
extra in-cluster port (`--in-cluster-port`, 443 otherwise), and pods reach it
through the `kubernetes` Service's ClusterIP, which forwards to its own port
(6443). `--in-cluster-port 443` brings the extra port back; a LoadBalancer
Service on 443 then answers on the other nodes only.

## NetworkPolicies

Nodes enforce NetworkPolicies with iptables, on crun and on the Docker
runtime (macOS servers on Docker Desktop or OrbStack); nothing else is
needed (no CNI plugin, no policy controller).

The API server does the selecting: for every pod it works out whether a
policy selects it (ingress, egress or both, from `policyTypes` or their
default: Egress only for policies with egress rules) and what is allowed,
as addresses and port numbers: `podSelector` and `namespaceSelector` peers
become the matching pods' IPs (the namespace's `kubernetes.io/metadata.name`
label included), an `ipBlock` its CIDR with the `except` ranges cut out,
named ports the number the target pod (ingress) or each destination pod
(egress) gives that name. It sends each node the rules of its pods,
recomputed when pods, namespaces or policies change (batched over 100 ms,
only what changed), and a pod's own rules before the pod. The agent loads
a pod's rules when its sandbox gets its address, before the first
container starts, so a selected pod has no moment without them.

On each node, one chain per isolated pod address, behind `LITEK8S-NETPOL`:

- `LITEK8S-FORWARD` jumps to it first, which sees traffic between pods of
  the node (bridged; iptables sees it through `br_netfilter` with
  `net.bridge.bridge-nf-call-iptables=1`, which the agent sets up when the
  first isolated pod appears; pod ports on the bridge are in hairpin mode,
  as the kubelet sets them, so a pod still reaches itself through its own
  Service), traffic arriving from and leaving to other
  nodes over the overlay, and traffic to anything outside. Service traffic
  is filtered after the ClusterIP's DNAT and before the masquerade, so the
  real backend and the real client are matched.
- `INPUT -i litek8s0` jumps to it: pods talking to the node itself, which
  is where the cluster DNS and the API server answer on the node they run on.

With the Docker runtime the same chains go into Docker's host network
namespace (the Linux VM of Docker Desktop or OrbStack, or the host itself
with a local Docker), loaded by the privileged `litek8s-service-proxy`
helper container that already holds the Service NAT rules (on a Linux host
where the agent is root, by the agent itself). Each node has its own
dispatcher, `LITEK8S-NETPOL-<hash of the node name>`, and pod chains
`LK8S-I<hash>-…`/`LK8S-E<hash>-…`, since one Docker may run the pods of
several agents; the dispatcher is hooked first into `FORWARD` (pods on the
`litek8s-pods` bridge talking to each other, and to anything outside, after
the Service DNAT) and `INPUT` (pods talking to the VM), and the hooks are
checked on every load, as Docker restarting rebuilds `FORWARD`. Bridged
traffic reaches iptables through `br_netfilter` (Docker Desktop and
OrbStack have it on; the helper turns it on when it can). When the Docker
host cannot filter (no `br_netfilter`, no privileged host-network helper,
as with rootless Docker or Podman), loading a pod's rules fails: an
isolated pod does not start, with the reason in its status and the agent's
log, and changes for running pods are retried and logged until they load;
nothing runs unprotected without a word. Probes, port-forwards and
NodePort relays run inside the pod's own network namespace there (Docker
may be in a VM the node cannot route to), so they are never filtered.

A packet to an isolated pod goes through its ingress chain, a packet from
one through its egress chain (between two pods of one node, both): allowed
peers and ports return, anything else is dropped. Replies (conntrack
ESTABLISHED/RELATED) always pass. So across nodes ingress is decided on the
destination's node and egress on the source's.

The cluster DNS is not a pod: the API server answers it. A policy peer that
would select CoreDNS (`namespaceSelector` matching `kube-system`, or none
in a policy of `kube-system`, and a `podSelector` matching `k8s-app:
kube-dns`, or an empty one) allows the DNS address in the pods'
resolv.conf; its port names are `dns` (UDP 53) and `dns-tcp` (TCP 53). An
egress policy without such a peer (or an ipBlock containing that address)
leaves the pod without DNS, as upstream. The usual rule works as it is:

```yaml
egress:
  - to:
      - namespaceSelector: {matchLabels: {kubernetes.io/metadata.name: kube-system}}
        podSelector: {matchLabels: {k8s-app: kube-dns}}
    ports: [{port: 53, protocol: UDP}, {port: 53, protocol: TCP}]
```

What it does not do:

- Traffic from the node to its own pods is always allowed: kubelet probes,
  and NodePort and LoadBalancer ports, which litek8s relays from a listener
  on the node (so the pod sees the node as the client, and a policy cannot
  tell clients of a NodePort apart; with Docker the relay connects from
  inside the pod).
- hostNetwork pods are neither selected nor peers (as upstream leaves it
  open).
- Peer sets follow pods with a short delay: a new pod is admitted by others
  once its address is known and pushed (fail closed); an address freed by a
  deleted peer and given to a new pod keeps the old pod's permissions until
  the next push (milliseconds to a second).
- A pod with `NET_ADMIN` can send packets with another pod's source address
  on its node's bridge (replies do not come back to it).
- IPv4 only; the rules are iptables (legacy or nft backend), one rule per
  (peer, port), fine for hundreds of pods per policy.

The chains are removed with the pod's address (the agent rewrites them
when pods go) and by `litek8s uninstall` with every other `LITEK8S-*`
chain; with Docker, an emptied dispatcher and its hooks stay in Docker's
host, like the Service NAT chain, until it restarts. Rule computation and rendering have unit tests
(`src/kube/netpol.rs`, `src/kube/agent/netpol.rs`, the push order in
`src/kube/agent/hub.rs`), and compat tier L3 has four policy cases
(`compat/cases/L3-networkpolicy.sh`).

Docker runtime (2026-11-14, `apiserver --runtime docker` on OrbStack
29.8, macOS arm64): L3 11/11, the four policy cases included.

Last run (2026-10-29, `bench/cluster.sh up 2`: two Ubuntu 24.04 arm64 VMs
under qemu/HVF, crun): L3 11/11 and M1's non-outage cases with
br_netfilter on; a pinned check with the database on one node and allowed
and denied clients on both; no connection from a denied pod got through
while `litek8s-apiserver` (server and local agent) restarted; every chain
gone after the pods were deleted.

## Testing it

`bench/nat-e2e.sh` boots three VMs: a server with a public address and two
homes, each running its agent in a network namespace behind its own NAT
(both homes on `10.99.0.0/24`). It checks that the homes, which cannot
reach each other, go through the relay with pod-to-pod and Services working
both ways, relayed bytes in the metrics and `litek8s tree`; that a port
forward on one router makes them direct with nothing relayed; that cutting
that path moves them back to the relay and restoring it back to direct; and
then runs the compat corpus's M1 (multi-node) and M2 (relay) tiers across
the NATs.

Last run (2026-10-21, omarchy: qemu + KVM, Ubuntu 24.04 amd64 guests, 2 vCPU
each): the homes were relayed 44 s after their agents started, went direct
27 s after the port forward, had traffic back through the relay 45 s after
their path was cut and were direct again 141 s after it came back (the next
handshake on the direct entry); M1 5/5 and M2 2/2.

`bench/relay-rtt.sh` checks relay choice by round trip on one Linux host,
rootless, with no VM: a 5-node dev cluster whose server does not relay, two
workers with WireGuard between them dropped (iptables in one's cell) and two
relay workers. The pair must go through a relay; that relay is slowed by
30 ms (netem on its cell's `eth0`) and the pair must move to the other one,
both sides agreeing, with overlay traffic between the two workers still
flowing. Last run (2026-11-09, omarchy): relayed 49 s after the cut, moved
20 s after the delay.

The route computation, observation, peer diffing and rules have unit tests
(`src/kube/agent/relay.rs`, `src/kube/agent/overlay.rs`, `src/kube/agent/rtt.rs`).

## Limits

- Detection is not instant: a path that breaks is relayed after about a
  minute (40 s without answers, then the next report and push); a path
  that comes back is used again once a handshake gets through on it, which
  can take up to the next WireGuard rekey (2-3 minutes).
- One relay hop: a pair is relayed only through a node both sides reach
  directly.
- IPv4 only; one WireGuard port per node.
- All nodes of a cluster must run a litek8s that reports peers (0.2 and
  later): an older agent never uses a relay.
