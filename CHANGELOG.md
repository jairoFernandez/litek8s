# Changelog

## 0.2.33

- **A server without a leader no longer spins a core** (#83, #84): the
  loops that wait for a leader (a write, a linearizable read, a write
  forwarded to the leader) waited on Raft's metrics channel through a
  receiver cloned from one openraft never marks as seen, so each wait
  returned at once. A server cut off from the others (its peers down, no
  quorum) kept one core at 100% for as long as it stayed alone. It now
  waits for Raft's state to change, or 200-300 ms, before trying again.

## 0.2.32

- **`litek8s ui` shows every node of a replicated control plane** (#80,
  #81): the machine reports Home is drawn from
  (`/litek8s/v1/{cpu,memory,disk}`) came from the answering server's own
  machine and the agents connected to it, so behind a load balancer the
  UI listed one node. A server now also asks the other servers for what
  they measure, in node-name order whichever server answers; one that does
  not answer is an error row for its node. `?node=<name>` reaches a node
  connected to another server. Under HA a server's machine reports under
  its member name.

## 0.2.31

- **Metrics from every server of a replicated control plane** (#75, #76,
  #77): each API server stores the samples of the node agents connected to
  it, and queries read only that store, so `litek8s top`, `kubectl top`,
  PromQL and alert rules saw one node per server, depending on which one
  answered. A query now asks the other servers for the matching series and
  merges them with its own; object state, which every server collects from
  the replicated store, counts once. A server that does not answer within
  5 s is left out of queries for 15 s; one that answers with an error (its
  store not open yet, while it starts) is asked again. Under HA a server's
  own metrics carry its name as `instance`.
- **Alerts are evaluated by the leader only** (#76): every server evaluated
  the rules and could send the same notification more than once. Now only
  the leader evaluates, notifies and writes `ALERTS`; the others forward
  `/litek8s/v1/alerts` and `/prometheus/api/v1/{rules,alerts}` to it.

## 0.2.30

- **`imagePullPolicy: Always` checks the registry again** (#64): once an
  image had been pulled, the node agent answered every later pod from the
  images it had already pulled, so the registry check the runtime
  implements never ran. A pod on a moving tag (`:main`, and `:latest`,
  which defaults to `Always`) silently ran the digest cached when the
  agent first pulled it, until the agent restarted: a `kubectl rollout
  restart` on a tag that had moved brought up the old image. The check is
  now made once per container start, so every (re)start picks up a digest
  pushed since, and a failed check is retried instead of falling back to
  the image on the node.
- **The footprint is measured again on every release**: the `footprint`
  workflow runs `bench/run.sh kube-crun k3s-minimal` in fresh 2 vCPU / 1 GiB
  guests under qemu+KVM, measuring the release's own published binary
  against k3s minimal, and weekly on `main`. The memory and CPU tables in
  [bench/RESULTS.md](bench/RESULTS.md) were measured by hand on v0.2.1 and
  stayed there while observability, HA, the overlay relay and the MCP server
  landed in the same binary: CI compared API latency but nothing watched
  what litek8s takes on a small node.
- **The published figures are the 0.2.29 ones**: the whole control plane
  idles at 28.4 MiB against k3s minimal's 637.5, 40.1 MiB with five nginx
  pods (k3s: 594.1), measured by the workflow on the released binary.
  README, the docs, the site and the hero all said 23 MiB, from v0.2.1. An
  A/B with `--authorization-mode=AlwaysAllow` (28.3 MiB) rules out the
  authn and RBAC that v0.2.1 lacked: the growth is the features since, and
  a binary that went from 38.3 to 45.4 MiB, which PSS counts.
- **The benchmark harness authenticates**, so it can measure any release
  from 0.2.12 on: `bench/node/probe.py` sent no credentials and every
  request it made was 401 once RBAC was on, and `bench/report.py` now
  reports the phases that did finish when one dies mid-write.

## 0.2.29

- **Post-quantum key exchange in TLS**: the TLS stack moves from ring to
  aws-lc-rs and prefers the hybrid X25519MLKEM768, so clients that list it
  first get it: Go 1.24+ (kubectl, client-go, Helm, Argo CD) and litek8s's
  own agents, Raft peers and clients. Recorded traffic cannot be decrypted
  later with a quantum computer. Keys written by earlier versions load
  unchanged, so HA servers can be upgraded one at a time.
- **A WireGuard preshared key per pair of nodes**: the overlay mixes a key
  derived from the cluster's secret and both nodes' public keys into each
  handshake, so overlay traffic recorded today stays secret if Curve25519
  is broken later. A pair gets it only when both agents support it (the
  `litek8s.dev/wireguard-psk` Node annotation), so nodes can be upgraded
  one at a time.
- **`--tls-san` on `apiserver` (and so `install server`, cluster files)**:
  more DNS names and IP addresses for the API server's serving
  certificate, as k3s's flag, for clients that reach the API under a name
  of their own and cannot override the TLS server name (Vault's Kubernetes
  auth calling TokenReview through a tunnel, a load balancer's DNS name).
  The certificate is issued again by the same CA whenever the names
  change, so joined nodes, kubeconfigs and the join token keep working.
  The CA's key is now kept in `tls.json`; clusters made by an earlier
  release never stored it, and keep their certificate (the server logs
  that `--tls-san` was not applied).

## 0.2.28

- **The object store is readable by its owner only**: `objects.wal` holds
  every object, Secrets included, and was written with the default umask
  (usually 0644) in a 0755 data directory, so any local user of a server
  could read the cluster's Secrets. The WAL is now created 0600, and the
  server takes group and other permissions off its data directory when it
  starts, as etcd does; existing WALs are rewritten 0600 on start.
- **A subPath an init container writes is used as it is**: the agent made
  every subPath of every container a directory when the pod's sandbox
  started, before the init containers ran, so an init container could not
  write `config.yaml` for the app to mount with `subPath: config.yaml` (it
  was already a directory). A missing subPath is now made when its
  container starts, as the kubelet does.
- **Endpoints and EndpointSlices with invalid addresses are refused**:
  Endpoints addresses must be IP addresses and ports 1–65535, and an
  EndpointSlice's addresses must match its `addressType`, as upstream
  checks them (except the loopback and link-local rules). Node agents
  already skipped them since 0.2.27.
- A subPath through a symlink in the middle of its path now says so
  (`goes through a symlink`) instead of "Not a directory".

## 0.2.27

- **A volume's subPath can no longer reach the node's files (crun)**: a
  container could replace a directory of an emptyDir or persistent volume
  with a symlink, and the next container mounting a subPath through it got
  whatever the link pointed at on the node, `/` included; the `chmod 0777`
  of fresh volumes and subPaths followed links too (CVE-2017-1002101 in
  Kubernetes). The agent now opens a subPath one component at a time,
  refuses symlinks and `..`, bind-mounts what it opened under the
  container's `subpaths/` and gives crun that mount, so nothing is
  resolved again between the check and the mount. A subPath naming a file
  (not a directory) now works too.
- **configMap, secret, downwardAPI and projected volumes are read-only**,
  whatever `readOnly` says, as in Kubernetes since 1.9.4
  (CVE-2017-1002102). Only the service account token's was: a container
  could write into the directory the agent keeps on the node and plant
  symlinks for the agent's next update or another container's subPath.
- **Endpoints can no longer add rules to the node's iptables**: the
  service proxy wrote each endpoint address into `iptables-restore` input
  as it came, so an address with a newline in it, from anyone allowed to
  write Endpoints, added rules of its own on every node. Addresses and the
  ClusterIP are now parsed (IPv4 for the NAT rules), ports must be
  1–65535, and anything else is skipped.
- **The server's keys are readable by their owner only**: `sa.key` (signs
  service account tokens), `tls.json` (the serving certificate and the
  client CA seed) and `join-token` were written with the default umask,
  usually 0644, so any local user of a server could make themselves
  cluster-admin. They, `client-ca.key` and the copies an HA server takes
  when it joins are now created 0600 and replaced atomically, and existing
  files are tightened when the server starts.

- **The docs and the agent skill tell the same story about building
  images**: the skill said a `docker build` on the cluster's socket makes
  the image a pod's `image:` right away, and listed `docker push` as
  unsupported, so an agent reading it missed that buildx keeps the image
  in its own builder without `--load`, and that pushes work. The skill now
  has a Builds section with the two builders (litek8s's own with
  `DOCKER_BUILDKIT=0`; buildx's BuildKit container, which needs `--load`
  and cannot `FROM` an image that only exists in litek8s), and the 501 of
  `POST /session` says the BuildKit API is not exposed instead of
  "BuildKit is not supported by litek8s". The Spanish docs had no
  "Pushing images" section and called `docker push` unsupported; the
  Docker API page now carries that rule in its description, so it shows
  up in `llms.txt`.
- **A connection to a Service without ready endpoints is refused at
  once**: the node's service proxy wrote no rule for a ClusterIP port
  with no endpoints, so the SYN went nowhere and the client waited for its
  TCP timeout (about two minutes on Linux). An app that started before its
  database (a NestJS API with Postgres in one `kubectl apply`) took 138 s
  to roll out instead of 12 s. The proxy now rejects those ports in the
  filter table, as kube-proxy does (`LITEK8S-SERVICES`, jumped to from
  FORWARD and OUTPUT), so clients get `connection refused` and retry.

## 0.2.26

- **Controllers keep reacting under a burst of writes**: the controllers
  read the store's change feed, which buffers 256 events; one that fell
  behind threw everything away and resynced, reading every object of the
  store twice (garbage collection's orphans and pending finalizers), on a
  runtime worker. With ~100,000 objects a resync took 0.3–1.9 s, so it fell
  behind again before it finished: under sustained writes a new Deployment
  waited ~4.7 s for its ReplicaSet. Controllers now catch up from the
  store's history as watches do, and a resync's garbage collection reads
  only uid, ownerReferences and finalizers, in one pass, on a blocking
  thread. On a laptop, 32 clients creating ConfigMaps on a store of
  ~100,000 objects: a Deployment's ReplicaSet appears after 75–174 ms
  instead of 4.7–4.9 s; full resyncs per benchmark run 285–328 → 41–46.
  Garbage collection after a deletion reads only that metadata too.
- **WAL compaction no longer stops the API server**: rewriting the WAL
  wrote and synced every object while holding the store's lock (84 ms with
  101,744 objects, 6 ms with 1,000, every ~20,000 writes), so every request
  waited. The snapshot is now written on its own thread; the lock is held
  to take the entries (pointers to the stored bytes) and to swap the files
  in. The slowest create in the benchmark: 83–139 ms → 26–30 ms.
- `cargo bench --bench api_load` reports p99.9 and has a
  `rollout_under_load` scenario: while 32 clients create ConfigMaps, how
  long a new Deployment waits for its ReplicaSet.

## 0.2.25

- **Invalid objects are refused as upstream refuses them**: names by kind
  (RFC 1123 subdomains, DNS-1123 labels for Namespaces, DNS-1035 labels for
  Services, generateName prefixes), label and annotation keys and values
  (256 KiB of annotations at most), workload selectors (required, not
  empty, matching the template's labels; `restartPolicy: Always` in their
  pods), pod specs (at least one container, unique valid container names,
  an image, valid container ports and protocols), Jobs and CronJobs
  (`restartPolicy` `OnFailure` or `Never`, no longer defaulted to
  `Always`) and Service ports and types, with kube-apiserver's field error
  messages (`Kind.group "name" is invalid: ...`). Updates ratchet: what an
  object stored earlier already gets wrong does not block its updates or
  its controller's status writes, only new problems are refused.

- **`docker push`**: the Docker API pushes images to OCI distribution
  registries with the progress Docker streams (`Preparing`, `Pushing` with
  a bar, `Pushed`, `Layer already exists`, `Mounted from`, the digest
  line). The image store keeps layers unpacked, so a layer goes up as the
  blob the registry already has, the blob it was pulled as (mounted within
  the same registry, or fetched again from where it came from), or a gzip
  tar made at push time whose digest is remembered for the next push. Built
  images keep their image ID; pulled images keep their manifest digest when
  their registry is reachable. Credentials come from `docker login`
  (`X-Registry-Auth`) or the registry configuration, with token and Basic
  auth; `localhost` registries are plain HTTP. Pulls now keep a manifest
  as the registry sent it, so pushing it on leaves the digest unchanged
  ([docker.md](docs/docker.md#pushing-images)).

- **Admission webhooks see the controllers' writes**: pods a ReplicaSet,
  Job, StatefulSet or DaemonSet creates, and every other object the
  server writes itself, go through mutating and validating webhooks and
  ValidatingAdmissionPolicies as kube-controller-manager's do, as user
  `system:kube-controller-manager`. Sidecar injectors (Istio, Linkerd,
  Vault Agent) now inject into a Deployment's pods, and Kyverno or
  Gatekeeper policies on pods hold for them. A ReplicaSet whose pods a
  webhook refuses or cannot reach records `FailedCreate` events
  (`Error creating: ...`) and its `ReplicaFailure` condition, and retries.
  Webhooks also get the request's real `userInfo` (they always saw
  `system:admin`).

- **Your users from OIDC, static tokens or a token webhook**: `litek8s
  apiserver` (and `install server`, which passes its flags on) takes
  kube-apiserver's authenticator flags. `--oidc-issuer-url` and
  `--oidc-client-id` accept ID tokens of an OpenID Connect provider (Dex,
  Keycloak, Google, Entra ID; keys from its discovery document, RS/PS/ES
  and EdDSA signatures, `--oidc-username-claim`/`-prefix`,
  `--oidc-groups-claim`/`-prefix`, `--oidc-required-claim`,
  `--oidc-ca-file`), `--token-auth-file` reads static tokens from a CSV,
  and `--authentication-token-webhook-config-file` sends every token the
  server does not know to a TokenReview service, its answers cached
  (`--authentication-token-webhook-cache-ttl`, default 2m). RBAC binds
  these users and groups like any other; kubectl gets OIDC tokens from a
  plugin such as kubelogin. The release notes no longer say the API has no
  client authentication (it has had it since 0.2.12).

- **NetworkPolicies on the Docker runtime**: macOS servers (Docker Desktop,
  OrbStack) and other Docker nodes enforce NetworkPolicies as crun nodes
  do (ingress and egress, pod and namespace selectors, ipBlock with
  except, named ports and endPort, default deny, the cluster DNS as a
  peer). The rules the server computes are the same; the agent loads them
  into Docker's host network namespace through the privileged
  `litek8s-service-proxy` helper, one dispatcher per node hooked first into
  `FORWARD` and `INPUT`, before a selected pod's containers start. A Docker
  host that cannot filter bridged traffic (no `br_netfilter`, rootless
  Docker) keeps isolated pods in `ContainerCreating` with the reason
  instead of running them unprotected. Probes, port-forwards and NodePort
  relays run inside the pod there and are never filtered. See
  [docs/networking.md](docs/networking.md#networkpolicies).

## 0.2.24

- **Rollouts that stop progressing fail**: the Deployment controller keeps
  the `Progressing` condition as upstream does (`NewReplicaSetCreated`,
  `ReplicaSetUpdated`, `NewReplicaSetAvailable`) and sets it to `False`,
  `ProgressDeadlineExceeded`, when a rollout makes no progress for
  `progressDeadlineSeconds` (default 600; paused Deployments never time
  out). `kubectl rollout status` then fails with `exceeded its progress
  deadline` instead of waiting, and Argo CD shows the app Degraded.
- **Tools in sbin are found with any PATH**: on Linux, litek8s appends the
  standard system directories (`/usr/local/sbin`, `/usr/sbin`, `/sbin`...)
  its PATH lacks before starting anything, so `iptables` and `ip` run where
  the preflight checks found them; a Debian user's PATH has no sbin, and
  `dev up` failed there with `failed to run iptables`
  ([#38](https://github.com/jairoFernandez/litek8s/issues/38)).
- **A rootless dev environment that fails to start says so at once**: when
  the cells' setup failed, the sandbox's PID 1 could not finish exiting
  (the network namespace holder was a zombie nobody reaped), so `dev up`
  waited a minute and ended with `the dev environment closed the
  connection`, leaving the supervisor and pasta behind. The sandbox now reaps
  every child, and `dev up` fails within a second with the environment's
  log.
- **An agent token that joins nodes and nothing else**: next to the join
  token, a server keeps an agent token in `<data-dir>/agent-token`
  (`K10<CA hash>::node:<secret>`, like k3s's `--agent-token`), derived from
  the join secret so every HA server has the same one. It joins nodes and
  opens their agent connection, but cannot add a server to the control plane,
  and as a bearer token it is no `system:masters` credential: it
  authenticates only a node that already joined, with its name and node
  password, as `system:node:<name>` (which may read Nodes). The server's
  startup line, `install server`, `install --ssh` and `cluster apply` hand
  it to agents; the join token is printed for servers only. Agents installed
  with the join token keep working. See [docs/auth.md](docs/auth.md).

## 0.2.23

- **GPUs and other devices from CDI specs**: on crun nodes the agent reads
  the Container Device Interface specs in `/etc/cdi` and `/var/run/cdi`
  (`nvidia-ctk cdi generate`, `amd-ctk`...) and advertises each kind as an
  extended resource, one unit per device (`nvidia.com/gpu: 2`). A container
  asking for it in its limits gets that many devices of its own, with their
  CDI edits (device nodes allowed in its device cgroup, driver mounts,
  environment, OCI hooks) applied to its `config.json`; which pod holds
  which device survives agent restarts (`cdi-allocations.json`). No device
  plugin or operator. `LITEK8S_CDI_SPEC_DIRS` changes the directories. See
  [docs/gpus.md](docs/gpus.md).
- **Signed releases with an SBOM**: every release archive (and
  `SHA256SUMS`) gets a GitHub artifact attestation with its SLSA build
  provenance, signed with Sigstore, and a CycloneDX SBOM of the Rust crates
  in the binary (attested on each archive and attached as
  `litek8s-<version>.cdx.json`). `gh attestation verify <archive> --repo
  jairoFernandez/litek8s` checks one; `LITEK8S_VERIFY=1` makes install.sh
  check it and fail otherwise. See
  [docs/install.md](docs/install.md#verify-a-release).

## 0.2.22

- **419/419 on the official Kubernetes v1.33 conformance suite** on
  Linux (crun, a two-node rootless dev cluster; k3s: 416/419). See
  [compat/CONFORMANCE.md](compat/CONFORMANCE.md).
- **Round trips between nodes, and relays chosen by them**: every node
  pings the others over the overlay every 10 s (UDP 7 on its overlay
  address) and exports `litek8s_overlay_peer_rtt_seconds{peer,via}` and
  `litek8s_overlay_peer_pings_lost_total{peer}`. A pair of nodes with no
  direct path now goes through the relay with the lowest round trip
  a → relay → b, and keeps it unless another is clearly faster (25 % + 2 ms);
  without measurements (agents of earlier versions) the relay is hashed as
  before. `bench/relay-rtt.sh` checks it on one Linux host, rootless: the
  pair moved off a relay slowed by 30 ms in 20 s.
  See [docs/networking.md](docs/networking.md#relays).
- **The kubelet's container events**: `Unhealthy` for each probe failure
  (saying what the probe checks), `Killing` before a liveness or startup
  restart, `BackOff` per crash-loop restart, `Failed` and `BackOff` for
  image pulls. Repeats are counted on one Event (`count`,
  `lastTimestamp`), as are Pulled/Created/Started in a crash loop.
- **Pods' `imagePullSecrets` are used**: the node reads the pod's
  `kubernetes.io/dockerconfigjson` (or `dockercfg`) Secrets, or its
  ServiceAccount's when it lists none, and pulls with the entry for the
  image's registry; a missing Secret gives a
  `FailedToRetrieveImagePullSecret` warning. See
  [docs/registries.md](docs/registries.md).
- **Fix: a `medium: Memory` emptyDir on crun nodes was a directory on
  disk**, not a tmpfs (the Docker runtime had it right). It is a tmpfs
  now, shared by the pod's containers.
- **Fix: an init container waiting for its first image pull showed
  `ContainerCreating`**; it shows `PodInitializing`, as with the kubelet
  (a conformance spec watches for it on a node that has to pull).
- `compat/conformance.sh` runs the suite with the kubectl of its version
  (a newer kubectl's `describe` output fails a spec).

## 0.2.21

- **Fix: a Job's `activeDeadlineSeconds` was not enforced while its pod
  stayed Pending.** The controller checked the deadline only when the Job or
  its pods changed; a pod that no node fits never changes, so the Job waited
  for ever (or until an unrelated event, such as another Job finishing). An
  active Job with a deadline is now requeued for the moment it passes and
  fails with `DeadlineExceeded`, like upstream.

## 0.2.20

- **`kubectl get` is 2.4× faster on the server**: building a Table copied
  every row and then the whole table once more before sending it (serde's
  `json!` copies any value put in it); it now moves them. On a laptop,
  1,000 ConfigMaps as a Table: 364 → 864 lists/s, p50 20.8 → 7.6 ms. Lists
  of custom resources and PartialObjectMetadata lose the same copy.

## 0.2.19

- **`litek8s volume move <claim> --to <node>`** moves a `local-path` volume
  to another node: with `--scale` it scales the StatefulSets/Deployments
  using the claim to 0, copies the data over SSH (the nodes `cluster apply`
  installed), checks files and bytes on both sides, re-creates the PV on the
  new node and the claim, and scales them back. The old copy stays until
  `--delete-source`. See [docs/clusters.md](docs/clusters.md#moving-a-volume-to-another-node).
- **Fix: a PersistentVolume with `persistentVolumeReclaimPolicy: Retain`
  kept its data only in name.** Deleting the PV object made its node remove
  the data directory whatever the policy; now only `Delete` does, as in
  Kubernetes.

## 0.2.18

- **Lists of built-in resources are up to 13× faster**: the store keeps
  every object as compact JSON, and a list now copies those bytes into the
  response instead of parsing each object and serializing it again; a label
  selector alone reads only `metadata.labels`. On a laptop, 1,000
  ConfigMaps: 507 → 6,616 lists/s (p99 33 → 2.1 ms); 100 of them by
  `labelSelector`: 865 → 5,667/s; `kubectl get` (Tables) +23%. Responses
  are byte for byte the same; Tables, PartialObjectMetadata and custom
  resources take the path they took before.
- **Speed benchmarks**: `cargo bench --bench api_load` drives an in-process
  API server (WAL on disk, controllers running) with concurrent HTTP
  clients and reports ops/s and p50/p90/p99 for get, create, patch, lists,
  watch latency and scheduling 100 replicas; `cargo bench --bench micro`
  covers the store, patches and JSON. Pull requests are compared with their
  base on the same CI runner (`bench/perf-compare.sh`). See
  [bench/PERF.md](bench/PERF.md).

## 0.2.17

- **`litek8s ui`'s Home works on clusters that are not litek8s** (k3s,
  kubeadm, managed ones): it no longer waits on "collecting…" forever or
  calls them "a litek8s". The header names the distribution and version from
  `/version`; CPU and memory are each node's use from `metrics.k8s.io`
  against its allocatable (what `kubectl top nodes` shows), added up or for
  the node `n` picks, with history graphs; the breakdowns are per node, near
  full in yellow or red; disk comes from the kubelets' `/stats/summary` when
  RBAC allows the node proxy, else "not available". Without metrics-server
  it says so. Docker, engine and VM lines, which are this machine's, are gone
  there. litek8s clusters are unchanged.
- **Pod certificates and ClusterTrustBundles, for Agent Substrate**:
  `certificates.k8s.io` `ClusterTrustBundle` and `PodCertificateRequest` are
  served in `v1` and `v1beta1` with Kubernetes 1.37's validation, and pods may
  project `podCertificate` and `clusterTrustBundle` sources: the node
  generates the key, asks for the certificate, waits for the signer, writes
  the files and renews them from `beginRefreshAt`; trust bundles follow their
  ClusterTrustBundles. Agent Substrate installs and runs gVisor actors on a
  single crun node (suspend/resume in about 110 ms). What it needed besides:
  [docs/substrate.md](docs/substrate.md).
- **exec and attach over SPDY**: client-go's `NewSPDYExecutor` (operators,
  installers, older kubectl) works, not only WebSocket clients.
- **Pods may listen on ports below 1024 and ping without privileges**: each
  pod's network namespace gets `net.ipv4.ip_unprivileged_port_start=0` and
  `net.ipv4.ping_group_range=0 2147483647`, as with containerd, unless the
  pod sets them.
- **`hostPath` `type`** is applied like the kubelet: `DirectoryOrCreate` and
  `FileOrCreate` create what is missing, the other types are checked.
- **`mountPropagation`**: `HostToContainer` (slave) and `Bidirectional`
  (shared, privileged containers only) bind mounts.
- **Fix: `fsGroup` could not read `defaultMode: 0600` files**: secret,
  configMap and projected files now get owner and group read, as the
  kubelet gives them.

## 0.2.16

- **`litek8s ui` has an Apps view (`0`) for Argo CD and litecd**: on
  clusters that serve `applications.argoproj.io` a tenth tab lists every
  Application with its sync, health, revision, when it last synced and
  what its operation says (running, failed), names the controller that
  runs them (Argo CD or litecd, with its version), and counts what is out
  of sync, progressing, degraded or syncing; `A` lists the
  ApplicationSets. `enter` opens an app: source, destination, policy,
  operation and conditions, then its resources with their sync and health
  (read from the live objects where Argo CD v3 leaves it out of the
  status, and from child Applications' own status), its sync history and
  its last sync's result per resource. `s` syncs after a dialog where `p`
  turns on prune and `f` force, `r`/`R` refresh and hard refresh, `T`
  terminates a running sync (asks); they patch the Application as the
  argocd CLI does, so they work for either controller (force and
  terminate are Argo CD only: litecd has neither, and the view says so),
  and are refused on read-only contexts. `D` and `d` open the diff and the describe in the
  Kubernetes view, and `esc` comes back. The tab is hidden on clusters
  without the CRD, and reads only while on screen.

## 0.2.15

- **`litek8s ui`: the CPU breakdown is scaled to the CPUs of what it shows**:
  for the whole cluster or a node, the box reads "7.5% of 16 CPUs = 1.2 CPUs
  of one" and its bars are drawn against all of them (`bar: 16 CPUs`), not
  against a single CPU.
- **Reserved and limit marks on the CPU and memory meters**: `│` where the
  pods' requests reach and `┃` where their limits do (yellow at 85%, red past
  100%), so a meter shows use against what the scheduler promised.
- **Fix: a server that also runs a node counted only its API data in the disk
  report**: the node agent's directory (images, pod volumes) is now added,
  with a shared filesystem counted once.

## 0.2.14

- **`litek8s ui` shows what the pods reserve, for the cluster and for each
  node**: under Home's CPU and memory meters, the pods' requests and limits
  against the nodes' allocatable resources (as `kubectl describe node`
  counts them) and how many pods have no limit, for the whole cluster or the
  node `n` picks; the Kubernetes view's nodes table gets `CPU REQ`, `CPU
  LIM`, `MEM REQ` and `MEM LIM` columns with each node's share. The meter is
  what is used now; this is what the scheduler has promised, and limits
  above 100% show that pods could ask for more than the nodes have.

## 0.2.13

- **`litek8s ui --context <remote litek8s>` shows that cluster while a dev
  cluster runs here**: Home took the local dev cluster's state (its VM's
  CPU and memory, uptime, "macOS VM", Docker socket) and showed it under the
  remote cluster, with the remote's pods; the remote's own nodes never
  filled the graphs. A remote context now always shows its nodes.
- `/litek8s/v1/{memory,cpu,disk}?node=...` decodes the query like every other
  parameter: `kubectl get --raw '/litek8s/v1/memory?node=*'` (sent as
  `%2A`) answered 404.

## 0.2.12

- **The API server authenticates clients and enforces RBAC** (breaking for
  servers; dev clusters are unchanged). Until now every client that reached
  the port was cluster admin, with or without a token: any pod could read
  every Secret or start privileged pods. `litek8s apiserver` now takes
  `--authorization-mode RBAC|RBAC-audit|AlwaysAllow` (default `RBAC`):
  - Authentication: service account tokens (signature, account, bound pod
    and audience checked, as TokenReview does), client certificates signed
    by the cluster's client CA (CN user, O groups; derived from the service
    account key, so every HA server has the same one; also written to
    `<data-dir>/client-ca.{crt,key}` for your own users), the join token
    (`system:masters`), and `Impersonate-*` headers (checked with the
    `impersonate` verb). Anonymous requests reach only `/healthz`,
    `/livez`, `/readyz`, `/version`, `/cacerts` and the OIDC discovery
    documents; anything else is 401. HA servers forward the authenticated
    user with writes they send to the leader.
  - Authorization: Role, ClusterRole, RoleBinding and ClusterRoleBinding
    are enforced (verbs, API groups, resources and subresources such as
    `pods/exec`, resourceNames, nonResourceURLs, wildcards); websocket
    exec/attach/port-forward need `create`, as in 1.33. `system:masters`
    may do anything; in-process controllers and node agents are not
    subject to it. New clusters get the default ClusterRoles (cluster-admin,
    admin/edit/view with aggregation, system:discovery, system:basic-user,
    system:public-info-viewer, system:auth-delegator, system:monitoring,
    system:service-account-issuer-discovery), their bindings and the
    `extension-apiserver-authentication-reader` Role; an aggregationRule
    controller keeps aggregated ClusterRoles' rules. Writing a role or
    binding that grants more than the author holds is refused unless they
    may `escalate` or `bind` it. SubjectAccessReview, LocalSubjectAccessReview,
    SelfSubjectAccessReview, SelfSubjectRulesReview and SelfSubjectReview
    answer for real (`kubectl auth can-i`, `kubectl auth whoami`).
  - `RBAC-audit` evaluates everything and allows anyway, logging each
    denial (`apiserver: RBAC-audit: DENY user=... get secrets namespace=...`)
    and each user's first use of a verb and resource (`ALLOW`), so a
    cluster can run its workloads for a while and get the RBAC its charts
    lack before switching to `RBAC`. `AlwaysAllow` is the old behavior.
  - The kubeconfig `apiserver --kubeconfig` writes (and so
    `/etc/litek8s/kubeconfig.yaml` of `litek8s install server`) is now
    `https://` with the cluster CA and a `system:admin` client certificate
    (group `system:masters`), mode 0600; `install server --ssh` and
    `cluster apply` put that certificate in the context they add, instead
    of the placeholder token. Re-run them after upgrading a server, or
    start it with `--authorization-mode AlwaysAllow` (or `RBAC-audit`)
    until you do.
  - Upgrading a server whose pods relied on being admin: their charts may
    need a Role or ClusterRole they never shipped. Start with
    `--authorization-mode RBAC-audit` and read the `DENY` lines.
  - Dev clusters (`litek8s dev`) stay `AlwaysAllow` on 127.0.0.1: nothing
    to do.
  - **Upgrading a cluster made with an earlier release**: docs/auth.md
    ("Upgrading a cluster made with an earlier litek8s") has the steps for a
    401 (`kubectl auth whoami` says `system:anonymous`) and for workloads
    that get 403. An older `litek8s` CLI running `cluster apply` (lkcloud
    calls the one on PATH) writes the placeholder token back: upgrade the
    CLI first. The MCP server serves the guide as `litek8s://docs/auth.md`
    and `litek8s://skill/references/auth-and-rbac.md`.
- **llms.txt**: litek8s.dev serves `/llms.txt` (every docs page with its
  description and markdown source) and `/llms-full.txt` (all of them in one
  file), built from the docs manifest, for agents looking for the docs.
- **`kubectl exec` and port-forward over WebSocket no longer drop after a
  minute**: client-go (kubectl 1.30+) pings the stream every few seconds and
  gives up when no pong comes back, so long exec sessions (a `mongorestore`
  fed through stdin, a quiet shell) died with `next reader: i/o timeout`.
  The API server now answers every ping with a pong.
- **LoadBalancer Services take a node's ExternalIP when it has one**
  (`--node-external-ip`), as k3s's servicelb does, instead of its InternalIP:
  external-dns no longer publishes a cloud VM's private address.
  `LITEK8S_LOADBALANCER_IP` still overrides both.
- **JSON patch `replace` of a missing member of an object sets it**, as
  Kubernetes' json-patch does: Vault's Kubernetes service registration
  patches its pod's `vault-active`/`vault-sealed` labels this way and got
  422, so the `vault-active` Service had no endpoints. A missing parent or an
  array index out of range is still an error.
- **NetworkPolicies are enforced** (crun nodes, i.e. Linux servers and
  agents): until now they were stored and served but every pod reached
  every pod. Ingress and egress, `podSelector`, `namespaceSelector` (alone
  and combined), `ipBlock` with `except`, numbered, named and ranged
  (`endPort`) ports over TCP, UDP and SCTP, `policyTypes` and their
  defaults, and the implicit deny for selected pods; replies always pass.
  The API server computes each pod's allowed peers (pod IPs per selector)
  and pushes changes to the pod's node when pods, namespaces or policies
  change, always before the pod itself, and the agent loads the pod's
  chains before its first container starts, so a selected pod is never
  open. Each node filters its own pods: ingress where the destination
  runs, egress where the source runs, across nodes over the WireGuard
  overlay; Service traffic is matched after its DNAT. The cluster DNS (the
  API server, not a pod) counts as the pod `k8s-app: kube-dns` in
  `kube-system`, so egress policies allow it only when they allow that.
  Traffic from the node itself (probes, NodePort relays) is allowed. Needs
  `br_netfilter` (loaded on demand) for pods on one node; pod bridge ports
  are now in hairpin mode, as the kubelet sets them, so a pod still reaches
  itself through its Service with it on. The Docker
  runtime (macOS) does not enforce policies. Details:
  [docs/networking.md](docs/networking.md#networkpolicies).

## 0.2.11

- **CRD columns with filters show their values**: `kubectl get` printed
  READY and STATUS empty for cert-manager's Certificates (and every column
  written like `.status.conditions[?(@.type=="Ready")].status`, as
  external-secrets and Argo use), so issued certificates looked unready.
  Printer columns now evaluate filters (`==`, `!=`, presence), `[*]`,
  negative indexes and quoted keys, join several matches with commas, and
  show columns with a priority above 0 only with `-o wide`, as upstream.
- **The platform example signs with Let's Encrypt on request**:
  `ISSUER=letsencrypt` makes every Ingress name a ClusterIssuer
  `letsencrypt` (ACME HTTP-01 through Traefik), so a platform on a server
  (`DOMAIN=<public IP>.sslip.io`, port 80 open) has UIs browsers trust with
  no CA to install; `ACME_EMAIL` and `ACME_SERVER` are optional. `up.sh`
  refuses it for `localhost` and other private names; the default stays
  `platform-ca`. litecd's `e2e/platform.patch` still applies.
- **`litek8s ui`'s Observe view shows each pod's CPU and memory against its
  limit**, so a pod near its ceiling stands out: `used/limit` and the
  share, green to red and bold from 90 %. Limits are summed over the
  containers and sidecars, and a pod with any container without a limit
  has none. Without a limit the request stands in (`r` before the share);
  with neither, `/—`. Memory is in Mi/Gi, as limits are written. At 80
  columns one sparkline is left, the sorted resource's; wide terminals
  keep both.
- **`sudo litek8s dev setup` installs what the rootless dev cluster lacks**:
  as root it now installs crun, uidmap, passt, iproute2 and iptables with
  apt, dnf, yum, zypper, apk or pacman before the AppArmor profile, and the
  hints name the binary by its full path (`sudo /home/you/.local/bin/litek8s
  dev setup`): sudo's secure_path leaves out `~/.local/bin`, where
  install.sh puts litek8s, so the bare `sudo litek8s` was "command not
  found". Checked on a fresh Ubuntu 26.04 (sudo-rs; crun, uidmap and passt
  missing).

## 0.2.10

- **`docker run -d` and pod starts return at once again when litek8s
  inherited `NOTIFY_SOCKET`** (started from a systemd notify unit, or from a
  shell or agent tool that has it): `crun start` waited for the container's
  READY=1, so the call lasted as long as the container, a server's
  forever, and `docker compose up -d` never returned. crun no longer gets
  the variable, as with containerd and Docker.
- `litek8s dev delete` or `dev down` of the last running cluster no longer
  ends with "the dev environment closed the connection": the reply reaches
  the client before the environment stops.
- Docs and skill: name the Docker socket on every command
  (`DOCKER_HOST=unix://... docker ...`); an `export` in one agent shell call
  does not reach the next, which then talks to the machine's own Docker.

## 0.2.9

- **Argo CD Applications in `litek8s ui` and `litek8s mcp`, through the
  Kubernetes API alone** (no argocd-server, no `argocd` CLI): `:apps` lists
  them with sync, health and revision; the tree of an app shows its
  resources and follows them live; `s` syncs (an `operation`, as the CLI
  writes it), `r` refreshes, terminate stops a running sync. Any controller
  that serves the Application CRD works. MCP tools
  `applications_list`, `application_status`, `application_sync`,
  `application_refresh`.
- **An app's diff with git:** `D` in the Applications views and the MCP tool
  `application_diff` show, per resource, the live object against git. They
  read it from a Secret `<app>.diff` (key `diff.json`) that the controller
  publishes; without one the view says so (Argo CD keeps its diffs in
  argocd-server: `argocd app diff`). The format is in docs/ui.md.
- **The dev VM's disk has a size to set:** `disk:` in config.yaml, `dev up
  --disk` and Settings grow the 64 GiB image in place (sparse, data kept,
  ext4 grown online). `dev status`/`dev list` and Home show its use against
  that size and the Mac's free space.
- **Home keeps Docker API containers out of the cluster's figures:** the
  meters are against the VM's or sandbox's own size, and the Docker
  socket's containers, images and volumes are in a box of their own.
- **StatefulSets and DaemonSets find their ControllerRevision again**
  (`creationTimestamp: null` in its data was dropped, so every reconcile
  tried to create it and rollbacks did not renumber it).
- Jobs: a work queue without completions starts no new pod once one
  succeeded. CronJobs: `?` in a day field matches every day and a stepped
  `*` restricts, as robfig/cron; after many missed runs the latest starts.
  Admission: DELETE reviews carry DeleteOptions; conversion webhooks at an
  IPv6 address.

## 0.2.8

- **The platform example's waves no longer stall:** an Application whose
  first sync failed (its CRDs not there yet) was never retried until the
  next commit, and the app of apps waited on it with every later wave.
  Applications now retry without end, and a wave waits until its
  Applications are synced as well as healthy. The README says how much
  memory the platform needs.
- **`litek8s ui` shows a remote cluster as a whole or node by node:** Home
  adds up every node's CPU, memory and disk (it showed only the API
  server's node), lists the nodes with their figures, and `n`/`N` switch to
  one node's breakdown and back. Each node measures its machine only when
  asked, while Home is on screen. The disk's free space is the nodes', not
  this machine's.
- **Connected to a remote litek8s, `litek8s ui` leaves out this machine's
  Docker tabs** (Containers, Images, Volumes, Free space): they showed the
  local engine, not the cluster's. They come back with a dev cluster; the
  other tabs keep their numbers.
- **Pods keep the Docker API across server restarts:** the Docker engine
  also listens on `/run/litek8s/docker-api/docker.sock`, alone in its
  directory. A pod that mounted the socket file (hostPath
  `/run/litek8s/docker.sock`) kept the old, deleted socket after the server
  restarted ("Cannot connect to the Docker daemon") until the pod itself
  restarted; mount the directory instead and set `DOCKER_HOST`. The old
  path is still served. The platform example's runners do so.

## 0.2.7

- **Pods reach the API server on 443 again when the node leaves 443 to
  LoadBalancer Services:** since 0.2.6 the API server opens no port 443 for
  pods on such nodes, but `kubernetes.default.svc` resolves to the API
  server's own address, so clients that use its port 443 (Argo CD's
  `https://kubernetes.default.svc`, pods created before the change) were
  refused. The service proxy now sends that address's port 443 to the port
  the API server listens on.

## 0.2.6

- **Servers leave port 443 to LoadBalancer Services:** `litek8s apiserver`
  also listened on 443 on every address (`--in-cluster-port`), which took
  the port an ingress controller's LoadBalancer Service wants on that
  machine (the request reached the API server: 404). When the node listens
  on LoadBalancer ports (the default since 0.2.5), the API server now opens
  no extra port and pods reach it through the `kubernetes` Service's
  ClusterIP (on 6443); `--in-cluster-port 443` keeps the old behavior.
- **`--docker-socket` starts when a pod got there first:** a pod that
  mounts the socket's path (hostPath) before the server creates it leaves
  an empty directory there, and the server then failed to start ("Address
  in use") until someone removed it. It now removes an empty directory or a
  stale socket at that path, and says so when a non-empty directory is in
  the way.
- **Cluster DNS resolves outside names on hosts that list an IPv6
  nameserver first:** it forwarded only to the host's first nameserver and
  over IPv4, so on such hosts (Debian images on some clouds) every name
  outside the cluster timed out in pods (Helm charts, image registries). It
  now tries each nameserver, IPv4 first, over the matching address family.

## 0.2.5

- **LoadBalancer Services on servers and nodes:** every machine now listens
  on a LoadBalancer Service's own ports (80, 443), not only on its
  NodePorts, like k3s's servicelb: an ingress controller is reachable on a
  cloud VM's public address. A port the machine already uses stays with its
  owner (logged); `--disable-loadbalancer-ports` on `apiserver` / `agent`
  keeps only the NodePorts. Dev clusters are unchanged.

## 0.2.4

- **`litek8s ui --context <a remote litek8s>`:** Home's memory is the whole
  node (litek8s, pods, the operating system, cache) instead of litek8s's few
  MB against the node's RAM; the CPU and memory graphs fill instead of
  staying at "collecting…"; the CPU row reads `litek8s`, not `litek8s (dev)`.
  `u`, `d` and `R`, which act on this machine's dev clusters, are refused
  there, the header names the context (`lab2 · remote`, not `dev`), and the
  Docker views say they read this machine's dev cluster instead of showing
  its socket's error in red. Clusters starts on that context's row.
- **`litek8s ui`:** `c` copies Home's API address and the selected
  context's name in Clusters, as the Kubernetes view already did for names
  and YAML.

## 0.2.3

- **Cluster DNS on multi-node clusters:** a node that joined while the API
  server was still starting was told there was no cluster DNS, and its pods
  resolved Service names on the Internet (e.g. `web` → 127.0.53.53). The
  server now welcomes agents only once DNS and the overlay are ready, and
  ClusterFirst pods get the cluster DNS alone, never the node's resolvers.
- **`litek8s ui`:** the Home breakdown bars agree with their numbers. Each
  bar is its row's value against a scale the box names (CPU: 1 CPU; memory:
  the VM's or sandbox's limit; disk: the total), not against the largest
  row; tiny values read `<0.1%` with at most a hairline and zero has no bar.
- **Private registries and mirrors:** a registry configuration in k3s's
  `registries.yaml` format (a k3s file works as is): mirrors per registry or
  `"*"` (tried in order before the registry, with rewrites), and per host a
  CA (`ca_file`, or `ca` inline), a client certificate,
  `insecure_skip_verify`, credentials (`username`/`password`, `auth`,
  `identitytoken`) and plain HTTP. Pod pulls and the Docker API's pulls use
  it. `litek8s apiserver` / `agent` read `/etc/litek8s/registries.yaml` (or
  `--registry-config FILE`) at start; `litek8s install ... --registries FILE`
  (also over `--ssh`) and `registries:` in cluster files install it;
  `litek8s dev up` gives its clusters `~/.litek8s/registries.yaml`.
  [docs/registries.md](docs/registries.md). Credentials a registry refuses
  now say so instead of `registry answered 401`.

## 0.2.2

- **`litek8s ui`:** `W` in the Kubernetes view switches a cluster that is
  not litek8s between read-only and read-write (confirm by typing the
  context's name; a red WRITE badge while it lasts; "remember" adds it to
  `writableContexts` in `ui.yaml`). Observe says when a cluster is not
  litek8s instead of showing empty charts.
- The API server publishes the OpenAPI definitions of the built-in types
  (Kubernetes 1.33) next to the CRDs' schemas, in `/openapi/v2` (JSON and
  protobuf) and `/openapi/v3`. Argo CD's `ServerSideApply=true` and
  `ServerSideDiff=true` work (they failed with `unable to resolve
  parseableType for GroupVersionKind`), and `kubectl explain` shows built-in
  types. Compat corpus case `argocd_ssa` (L4).
- `examples/platform/`: a developer platform on one dev cluster (Gitea with
  Actions, Argo CD GitOps, Argo Workflows, Atlantis with OpenTofu, OpenBao
  with external-secrets, a sample app deployed on push).
- Docs: [litek8s next to the Kubernetes you already run](docs/alongside.md);
  [CI](docs/ci.md) measured against kind, the runner's dockerd and Docker
  in Docker; memory re-measured on v0.2.1 (the whole control plane idles at
  23.2 MiB, k3s minimal 567 MiB).

## 0.2.1

- **CI:** a GitHub Action, `jairoFernandez/litek8s/.github/actions/setup-litek8s`,
  gives a job a cluster and a Docker API (replacing `helm/kind-action` and
  the runner's dockerd), with Helm, compose and multi-node examples in
  `examples/github-actions/` and a script for other CI systems
  (`examples/ci/litek8s-ci.sh`). Measurements in [docs/ci.md](docs/ci.md).
- Image pulls no longer hang when a connection to a registry stalls: each
  address gets 10 s to connect and 15 s for the TLS handshake before the
  next one is tried, and small responses must arrive within a minute. On
  GitHub's runners pasta dropped such flows, leaving pods in
  `ContainerCreating` for good.
- `LITEK8S_DEV_NETWORK=slirp4netns` makes `litek8s dev` use slirp4netns
  even where pasta is installed.
- build.rs no longer makes every build rerun it (and rebuild the crate) in a
  checkout without `.git/packed-refs`.

## 0.2.0

litek8s is now only the Kubernetes distribution. The original Docker-backed
daemon (`litek8s serve`, `litek8s.dev/v1alpha1` manifests, SSH nodes, its
own Raft and WireGuard hub) and the experimental distributed LLM compute are
gone: about 25,000 lines of Rust, all with Kubernetes-native replacements that
shipped before this release.

### Removed commands and their replacements

| removed | use instead |
|---|---|
| `litek8s serve` | `litek8s dev up` for a local cluster, `litek8s apiserver` (or `litek8s install server`) for a real one |
| `litek8s apply`, `get`, `describe`, `delete` | `kubectl apply/get/describe/delete` (standard Deployments, Services, ...) against that cluster |
| `litek8s events` | `kubectl get events` (or `kubectl events`) |
| `litek8s proxy` | `kubectl port-forward`; NodePorts appear on `localhost` with `litek8s dev` |
| `litek8s service add` | a Kubernetes Service (`kubectl expose deployment ...`) |
| `litek8s node add` | `litek8s install agent --ssh user@host --join ... --token ...` ([docs/clusters.md](docs/clusters.md)) |
| `litek8s node cordon/drain/uncordon` | `kubectl cordon/drain/uncordon` |
| `litek8s control-plane join/status` | `litek8s apiserver --cluster-init` / `--server URL --token T` (or `install server` with those flags), `litek8s server list/remove`, `litek8s lb` ([docs/ha.md](docs/ha.md)) |
| `litek8s vpn ...` | the pod overlay every node joins on its own, with relaying for nodes behind NAT ([docs/networking.md](docs/networking.md)) |
| `litek8s infra init` | provision machines with your own tooling (Terraform, cloud-init running `install.sh server\|agent ...`), then `litek8s cluster apply -f cluster.yaml` |
| `litek8s cluster` (Docker-container clusters, removed earlier) | `litek8s cluster apply -f` for machines over SSH, `litek8s dev up --nodes N` for local multi-node clusters |
| `litek8s llm`, `model`, `tensor`, `pipeline` | llama.cpp's RPC backend as a DaemonSet: [examples/llm-rpc](examples/llm-rpc/README.md), [docs/llm-cluster.md](docs/llm-cluster.md) |
| `litek8s agent` without `--join` (the daemon's SSH node agent) | `litek8s agent --join URL --token T` (`--join` is now required) |
| `litek8s logs <deployment>` of the daemon | `litek8s logs <pod regex>` or `kubectl logs` |

### Other changes

- `litek8s top` and `litek8s tree` always show the current kube context
  (or `--context`); they no longer look for a daemon first.
- The global `--socket-path` and `--server` flags are gone (`agent`, `lb`
  and `server` keep their own `--server`).
- The `llm` cargo feature is gone and with it the memmap2, safetensors,
  tokenizers (oniguruma) and half dependencies; the crate has no features
  left, so `--no-default-features` is no longer needed for the release build.
- The release binary is 17 % smaller: 32.2 MiB instead of 38.7 MiB
  (macOS arm64, stripped).
- `cargo test` no longer needs a Docker API (the Docker-driven tests were
  the daemon's).
- The daemon's files can be deleted by hand: `state.json`, `vpn/` and
  `weights/` in the data directory (`~/.local/share/litek8s` on Linux,
  `~/Library/Application Support/dev.litek8s` on macOS) and
  `$XDG_RUNTIME_DIR/litek8s/{daemon,agent}.sock`. Nothing else litek8s
  keeps is affected.
- Removed docs: docs/legacy-daemon.md, docs/legacy-daemon-demo.md,
  docs/llm.md; the v1alpha1 examples and the Terraform scaffolding under
  `infra/`.

## 0.1.2

See the [GitHub release](https://github.com/jairoFernandez/litek8s/releases/tag/v0.1.2).
