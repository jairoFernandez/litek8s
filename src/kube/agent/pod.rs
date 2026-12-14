//! One task per pod: brings the pod up (volumes, sandbox, init containers,
//! containers), restarts containers per `restartPolicy` with back-off, runs
//! probes, and reports status when it changes. It reacts to messages (pod
//! updates, container exits from the runtime's event stream, probe results)
//! and to its own back-off timers; it never polls the runtime.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::cdi;
use super::podcert;
use super::probe::{self, ProbeKind, ProbeResult, ProbeTarget};
use super::protocol::Message;
use super::runtime::{
    ContainerSpec, LABEL_ATTEMPT, LABEL_CONTAINER, LABEL_HASH, LABEL_NODE, LABEL_POD_NAME, LABEL_POD_NAMESPACE, LABEL_POD_UID, LABEL_ROLE,
    MountSource, MountSpec, PodRuntime, Propagation, SandboxInfo, SandboxSpec,
};
use super::volumes::{self, Prepared};
use super::{Agent, PodView};
use crate::kube::controllers::util::hash_of;
use crate::kube::quantity;

pub(crate) enum PodMsg {
    Update(Value),
    Delete,
    Died(String),
    Probe(ProbeResult),
    /// Something the worker waits for happened (an image pull finished).
    Wake,
    /// A ConfigMap or Secret changed; refresh volumes that project it.
    ObjectChanged { resource: String, namespace: String, name: String },
}

const MAX_BACKOFF: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
enum State {
    Waiting { reason: String, message: Option<String> },
    Running { started_at: String },
    Terminated { exit_code: i64, reason: String, message: Option<String>, started_at: String, finished_at: String, id: String },
}

struct Container {
    name: String,
    spec: Value,
    init: bool,
    /// An init container with `restartPolicy: Always` (a native sidecar).
    sidecar: bool,
    /// Added through `pods/ephemeralcontainers`: runs once, never restarts,
    /// and is not part of the pod's phase or readiness.
    ephemeral: bool,
    id: Option<String>,
    previous_id: Option<String>,
    attempts: u32,
    state: State,
    last_state: Option<State>,
    image_id: String,
    ready: bool,
    started: bool,
    started_tx: Option<watch::Sender<bool>>,
    probes: Vec<JoinHandle<()>>,
    counters: HashMap<ProbeKind, (u32, u32)>,
    backoff: Duration,
    next_start: Option<Instant>,
    running_since: Option<Instant>,
    /// The attempt whose registry check `imagePullPolicy: Always` already
    /// asked for. Without it the check would be asked again on every poll
    /// while its own pull is in flight, and the container would never leave
    /// ContainerCreating.
    pull_checked: Option<u32>,
}

impl Container {
    fn new(spec: &Value, init: bool) -> Self {
        let sidecar = init && spec.get("restartPolicy").and_then(Value::as_str) == Some("Always");
        Self {
            name: spec.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
            spec: spec.clone(),
            init,
            sidecar,
            ephemeral: false,
            id: None,
            previous_id: None,
            attempts: 0,
            state: State::Waiting { reason: if init { "PodInitializing" } else { "ContainerCreating" }.into(), message: None },
            last_state: None,
            image_id: String::new(),
            ready: false,
            started: false,
            started_tx: None,
            probes: Vec::new(),
            counters: HashMap::new(),
            backoff: Duration::ZERO,
            next_start: None,
            running_since: None,
            pull_checked: None,
        }
    }

    fn image(&self) -> &str {
        self.spec.get("image").and_then(Value::as_str).unwrap_or_default()
    }

    fn running(&self) -> bool {
        matches!(self.state, State::Running { .. })
    }

    fn exit_code(&self) -> Option<i64> {
        match &self.state {
            State::Terminated { exit_code, .. } => Some(*exit_code),
            _ => None,
        }
    }

    fn stop_probes(&mut self) {
        for p in self.probes.drain(..) {
            p.abort();
        }
        self.started_tx = None;
        self.counters.clear();
    }

    fn due(&self) -> bool {
        self.next_start.is_none_or(|t| t <= Instant::now())
    }
}

struct Worker<R: PodRuntime> {
    agent: Arc<Agent<R>>,
    pod: Value,
    uid: String,
    ns: String,
    name: String,
    tx: mpsc::UnboundedSender<PodMsg>,
    dir: PathBuf,
    volumes: Option<HashMap<String, Prepared>>,
    sandbox: Option<SandboxInfo>,
    sandbox_stopped: bool,
    init: Vec<Container>,
    main: Vec<Container>,
    /// Set once every init container has completed.
    initialized: bool,
    failed: Option<(String, String)>,
    blocked: Option<(String, String)>,
    start_time: String,
    condition_times: HashMap<String, (String, String)>,
    last_sent: Option<Value>,
    wake_at: Option<Instant>,
    /// An answer to a pending PodCertificateRequest arrived.
    certs_due_now: bool,
    node: Value,
    /// The pod's `imagePullSecrets` as last read (`None`: read them before
    /// the next pull).
    pull_secrets: Option<Vec<Value>>,
}

/// An init container waiting for its image shows `PodInitializing`, as
/// with the kubelet, which publishes no status in the middle of a pull;
/// pull errors (`ErrImagePull`, `ImagePullBackOff`) show as they are.
fn init_shows_initializing(init: bool, reason: &str) -> bool {
    init && reason == "ContainerCreating"
}

fn now_str() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn s<'a>(v: &'a Value, ptr: &str) -> &'a str {
    v.pointer(ptr).and_then(Value::as_str).unwrap_or_default()
}

pub(crate) async fn run<R: PodRuntime>(
    agent: Arc<Agent<R>>,
    pod: Value,
    tx: mpsc::UnboundedSender<PodMsg>,
    mut rx: mpsc::UnboundedReceiver<PodMsg>,
) {
    let uid = s(&pod, "/metadata/uid").to_string();
    let containers = |field: &str, init: bool| -> Vec<Container> {
        pod.pointer(field)
            .and_then(Value::as_array)
            .map(|cs| cs.iter().map(|c| Container::new(c, init)).collect())
            .unwrap_or_default()
    };
    let mut w = Worker {
        dir: agent.config().root_dir.join("pods").join(&uid),
        node: agent.config().node.clone(),
        agent: agent.clone(),
        ns: s(&pod, "/metadata/namespace").to_string(),
        name: s(&pod, "/metadata/name").to_string(),
        init: containers("/spec/initContainers", true),
        main: containers("/spec/containers", false)
            .into_iter()
            .chain(containers("/spec/ephemeralContainers", false).into_iter().map(|mut c| {
                c.ephemeral = true;
                c
            }))
            .collect(),
        initialized: false,
        uid,
        tx,
        volumes: None,
        sandbox: None,
        sandbox_stopped: false,
        failed: None,
        blocked: None,
        start_time: s(&pod, "/status/startTime").to_string(),
        condition_times: HashMap::new(),
        last_sent: None,
        wake_at: None,
        certs_due_now: false,
        pull_secrets: None,
        pod,
    };
    if w.start_time.is_empty() {
        w.start_time = now_str();
    }
    if w.init.is_empty() {
        w.initialized = true;
    }
    let finished = matches!(s(&w.pod, "/status/phase"), "Succeeded" | "Failed");
    w.adopt().await;
    if finished && w.sandbox.is_none() {
        // A pod that finished before this agent started (a node restart):
        // like the kubelet, never run it again; its status stays as stored.
        while let Some(msg) = rx.recv().await {
            match msg {
                PodMsg::Delete => break,
                PodMsg::Update(pod) if pod.pointer("/metadata/deletionTimestamp").is_some_and(|v| !v.is_null()) => {
                    w.pod = pod;
                    break;
                }
                _ => {}
            }
        }
        w.teardown().await;
        return;
    }
    let mut link = agent.subscribe_link();
    let deleting = |pod: &Value| pod.pointer("/metadata/deletionTimestamp").is_some_and(|v| !v.is_null());
    loop {
        if deleting(&w.pod) {
            break;
        }
        w.step().await;
        w.refresh_certificates().await;
        w.publish_view();
        w.report().await;
        let wake = w.wake_at.take();
        tokio::select! {
            msg = rx.recv() => match msg {
                None | Some(PodMsg::Delete) => break,
                Some(PodMsg::Update(pod)) => w.update(pod).await,
                Some(PodMsg::Died(id)) => w.on_exit(&id).await,
                Some(PodMsg::Probe(result)) => w.on_probe(result).await,
                Some(PodMsg::Wake) => {}
                Some(PodMsg::ObjectChanged { resource, namespace, name }) => {
                    let relevant = match resource.as_str() {
                        "clustertrustbundles" => volumes::uses_trust_bundles(&w.pod),
                        // An answer to this pod's request: `step` (no volumes
                        // yet) or the refresh picks it up now.
                        "podcertificaterequests" => {
                            if namespace == w.ns && podcert::waits_for(&w.dir, &name) {
                                w.certs_due_now = true;
                            }
                            false
                        }
                        _ => namespace == w.ns && volumes::uses_object(&w.pod, &resource, &name),
                    };
                    if relevant && w.volumes.is_some() {
                        if let Ok(v) = w.agent.prepare_volumes(&w.pod, &w.dir, &w.node).await {
                            w.volumes = Some(v);
                        }
                    }
                }
            },
            _ = sleep_until(wake) => {}
            changed = link.changed() => {
                if changed.is_err() {
                    break;
                }
                // Reconnected: send the full status again.
                w.last_sent = None;
            }
        }
    }
    w.teardown().await;
    if deleting(&w.pod) {
        // Graceful deletion: the object goes once its containers are gone.
        if let Some(link) = agent.link() {
            link.send(Message::PodTerminated { namespace: w.ns.clone(), name: w.name.clone(), uid: w.uid.clone() }).await;
        }
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl<R: PodRuntime> Worker<R> {
    fn wake_in(&mut self, delay: Duration) {
        let at = Instant::now() + delay;
        self.wake_at = Some(self.wake_at.map_or(at, |w| w.min(at)));
    }

    fn restart_policy(&self) -> &str {
        match s(&self.pod, "/spec/restartPolicy") {
            "" => "Always",
            p => p,
        }
    }

    fn host_network(&self) -> bool {
        self.pod.pointer("/spec/hostNetwork").and_then(Value::as_bool) == Some(true)
    }

    fn pod_ip(&self) -> String {
        if self.host_network() {
            return self.agent.config().node_ip.clone();
        }
        self.sandbox.as_ref().and_then(|s| s.ip.clone()).unwrap_or_default()
    }

    fn container_hash(spec: &Value) -> String {
        hash_of(spec)
    }

    fn container_name(&self, c: &Container) -> String {
        format!("k8s_{}_{}_{}_{}_{}", c.name, self.name, self.ns, &self.uid[..8.min(self.uid.len())], c.attempts)
    }

    fn labels(&self) -> HashMap<String, String> {
        HashMap::from([
            (LABEL_POD_UID.to_string(), self.uid.clone()),
            (LABEL_POD_NAME.to_string(), self.name.clone()),
            (LABEL_POD_NAMESPACE.to_string(), self.ns.clone()),
            (LABEL_NODE.to_string(), self.agent.config().node_name.clone()),
        ])
    }

    /// Pick up a sandbox and running containers left by a previous agent
    /// (the API server restarted with its pods intact).
    async fn adopt(&mut self) {
        let Ok(existing) = self.agent.runtime().list().await else { return };
        let mine: Vec<_> = existing.into_iter().filter(|c| c.labels.get(LABEL_POD_UID) == Some(&self.uid)).collect();
        let sandbox = mine.iter().find(|c| c.labels.get(LABEL_ROLE).map(String::as_str) == Some("sandbox") && c.running);
        let Some(sandbox) = sandbox else {
            for c in &mine {
                let _ = self.agent.runtime().remove(&c.id).await;
            }
            return;
        };
        let ip = self.agent.runtime().sandbox_ip(&sandbox.id).await.ok().flatten();
        if let (Some(np), Some(ip)) = (self.agent.netpol(), ip.as_deref()) {
            if let Err(e) = np.register(&self.uid, ip).await {
                eprintln!("node-agent: network policy of pod {}/{}: {e:#}", self.ns, self.name);
            }
        }
        self.sandbox = Some(SandboxInfo { id: sandbox.id.clone(), ip });
        let all_inits_done = !mine.is_empty();
        for c in &mine {
            if c.labels.get(LABEL_ROLE).map(String::as_str) == Some("sandbox") {
                continue;
            }
            let cname = c.labels.get(LABEL_CONTAINER).cloned().unwrap_or_default();
            let attempt: u32 = c.labels.get(LABEL_ATTEMPT).and_then(|a| a.parse().ok()).unwrap_or(0);
            let hash = c.labels.get(LABEL_HASH).cloned().unwrap_or_default();
            let slot = self.main.iter_mut().chain(self.init.iter_mut()).find(|x| x.name == cname);
            match slot {
                Some(slot) if c.running && Self::container_hash(&slot.spec) == hash && slot.id.is_none() => {
                    let info = self.agent.runtime().inspect(&c.id).await.ok().flatten().unwrap_or_default();
                    slot.id = Some(c.id.clone());
                    slot.attempts = attempt + 1;
                    slot.image_id = info.image_id;
                    slot.state = State::Running { started_at: info.started_at.as_deref().map(normalize_time).unwrap_or_else(now_str) };
                    slot.running_since = Some(Instant::now());
                    self.agent.track_container(&c.id, &self.uid);
                }
                _ => {
                    let _ = self.agent.runtime().remove(&c.id).await;
                }
            }
        }
        if all_inits_done && self.main.iter().any(|c| c.id.is_some()) {
            // The main containers ran, so init containers had completed.
            self.initialized = true;
            for c in self.init.iter_mut().filter(|c| !c.sidecar) {
                c.state = State::Terminated {
                    exit_code: 0,
                    reason: "Completed".into(),
                    message: None,
                    started_at: now_str(),
                    finished_at: now_str(),
                    id: String::new(),
                };
            }
        }
        let indices: Vec<(bool, usize)> = self
            .main
            .iter()
            .enumerate()
            .filter(|(_, c)| c.running())
            .map(|(i, _)| (false, i))
            .chain(self.init.iter().enumerate().filter(|(_, c)| c.running()).map(|(i, _)| (true, i)))
            .collect();
        for (init, i) in indices {
            self.start_probes(init, i);
        }
    }

    async fn update(&mut self, pod: Value) {
        // Image changes are the one mutable part of a pod's containers.
        let images = |p: &Value, field: &str| -> Vec<(String, String)> {
            p.pointer(field)
                .and_then(Value::as_array)
                .map(|cs| cs.iter().map(|c| (s(c, "/name").to_string(), s(c, "/image").to_string())).collect())
                .unwrap_or_default()
        };
        let new_images = images(&pod, "/spec/containers");
        let new_specs: Vec<Value> = pod.pointer("/spec/containers").and_then(Value::as_array).cloned().unwrap_or_default();
        for c in self.main.iter_mut() {
            if let Some((_, image)) = new_images.iter().find(|(n, _)| *n == c.name) {
                if image != c.image() {
                    if let Some(spec) = new_specs.iter().find(|sp| s(sp, "/name") == c.name) {
                        c.spec = spec.clone();
                    }
                    if let Some(id) = c.id.clone() {
                        let _ = self.agent.runtime().stop(&id, Duration::from_secs(10)).await;
                    }
                    c.next_start = None;
                    c.backoff = Duration::ZERO;
                }
            }
        }
        for ec in pod.pointer("/spec/ephemeralContainers").and_then(Value::as_array).into_iter().flatten() {
            let name = s(ec, "/name");
            if !self.main.iter().any(|c| c.name == name) {
                let mut c = Container::new(ec, false);
                c.ephemeral = true;
                self.main.push(c);
            }
        }
        let metadata_changed = ["/metadata/labels", "/metadata/annotations"].iter().any(|p| self.pod.pointer(p) != pod.pointer(p));
        self.pod = pod;
        // downwardAPI volumes show labels and annotations: refresh them.
        if metadata_changed && self.volumes.is_some() && self.pod.pointer("/spec/volumes").is_some_and(|v| v.to_string().contains("\"fieldRef\"")) {
            if let Ok(v) = self.agent.prepare_volumes(&self.pod, &self.dir, &self.node).await {
                self.volumes = Some(v);
            }
        }
    }

    async fn step(&mut self) {
        // spec.activeDeadlineSeconds: the pod fails once it has been active
        // that long, and its containers are stopped.
        if self.failed.is_none() && !self.succeeded() {
            if let Some(deadline) = self.pod.pointer("/spec/activeDeadlineSeconds").and_then(Value::as_i64) {
                let started = chrono::DateTime::parse_from_rfc3339(&self.start_time).map(|t| t.with_timezone(&chrono::Utc)).unwrap_or_else(|_| chrono::Utc::now());
                let left = deadline - (chrono::Utc::now() - started).num_seconds();
                if left <= 0 {
                    self.failed = Some(("DeadlineExceeded".into(), format!("Pod was active on the node longer than the specified deadline")));
                    let rt = self.agent.runtime().clone();
                    for c in self.main.iter().chain(self.init.iter()).filter(|c| c.running()) {
                        if let Some(id) = c.id.clone() {
                            let rt = rt.clone();
                            tokio::spawn(async move { rt.stop(&id, Duration::from_secs(2)).await });
                        }
                    }
                } else {
                    self.wake_in(Duration::from_secs(left as u64));
                }
            }
        }
        if self.failed.is_some() || self.succeeded() {
            // Finished: free the sandbox (and its address); exited
            // containers stay for `kubectl logs`.
            if let Some(sb) = self.sandbox.as_ref().filter(|_| !self.sandbox_stopped) {
                let id = sb.id.clone();
                self.sandbox_stopped = true;
                let rt = self.agent.runtime().clone();
                tokio::spawn(async move { rt.stop(&id, Duration::from_secs(1)).await });
            }
            return;
        }
        self.blocked = None;
        if self.volumes.is_none() {
            match self.agent.prepare_volumes(&self.pod, &self.dir, &self.node).await {
                Ok(v) => self.volumes = Some(v),
                Err(e) => {
                    self.blocked = Some(("ContainerCreating".into(), format!("MountVolume.SetUp failed: {e}")));
                    self.wake_in(Duration::from_secs(2));
                    return;
                }
            }
        }
        if self.sandbox.is_none() {
            match self.run_sandbox().await {
                Ok(sb) => self.sandbox = Some(sb),
                Err(e) => {
                    self.blocked = Some(("ContainerCreating".into(), format!("Failed to create pod sandbox: {e:#}")));
                    self.wake_in(Duration::from_secs(3));
                    return;
                }
            }
        }

        if !self.initialized {
            for i in 0..self.init.len() {
                let c = &self.init[i];
                if c.sidecar {
                    if !c.running() && c.due() {
                        if !self.start(true, i).await {
                            return;
                        }
                    } else if !c.running() {
                        self.wake_until(true, i);
                        return;
                    }
                    if !self.init[i].started {
                        return;
                    }
                    continue;
                }
                match c.exit_code() {
                    Some(0) => continue,
                    Some(_) if self.restart_policy() == "Never" => {
                        self.failed = Some(("Failed".into(), format!("init container {} failed", c.name)));
                        return;
                    }
                    _ if c.running() => return,
                    _ => {
                        if c.due() {
                            self.start(true, i).await;
                        } else {
                            self.wake_until(true, i);
                        }
                        return;
                    }
                }
            }
            self.initialized = true;
        }

        let policy = self.restart_policy().to_string();
        for i in 0..self.main.len() {
            let c = &self.main[i];
            let wants_start = match &c.state {
                State::Running { .. } => false,
                State::Waiting { .. } => !c.ephemeral || c.attempts == 0,
                State::Terminated { .. } if c.ephemeral => false,
                State::Terminated { exit_code, .. } => policy == "Always" || (policy == "OnFailure" && *exit_code != 0),
            };
            if wants_start {
                let first = c.attempts == 0 && !c.ephemeral;
                if c.due() {
                    // Like the kubelet, containers first start in order: one
                    // still pulling its image holds back the ones after it.
                    let pulling = |c: &Container| matches!(&c.state, State::Waiting { reason, .. } if reason == "ContainerCreating");
                    if !self.start(false, i).await && first && pulling(&self.main[i]) {
                        break;
                    }
                } else {
                    self.wake_until(false, i);
                }
            }
        }
        // Sidecars restart too, once the pod is up.
        for i in 0..self.init.len() {
            let c = &self.init[i];
            if c.sidecar && !c.running() {
                if c.due() {
                    self.start(true, i).await;
                } else {
                    self.wake_until(true, i);
                }
            }
        }
    }

    fn wake_until(&mut self, init: bool, i: usize) {
        let c = if init { &self.init[i] } else { &self.main[i] };
        if let Some(t) = c.next_start {
            let delay = t.saturating_duration_since(Instant::now());
            self.wake_in(delay);
        }
    }

    /// A fresh, world-writable file for this attempt's termination message.
    fn termination_file(&self, c: &Container) -> Option<PathBuf> {
        let dir = self.dir.join("termination");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("{}-{}", c.name, c.attempts));
        std::fs::write(&path, b"").ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777));
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666));
        }
        Some(path)
    }

    /// The message of a container that just exited: its termination message
    /// file, or with `FallbackToLogsOnError` the end of its log on failure.
    async fn termination_message(&self, c: &Container, id: &str, exit_code: i64) -> Option<String> {
        let path = self.dir.join("termination").join(format!("{}-{}", c.name, c.attempts.saturating_sub(1)));
        let bytes = std::fs::read(&path).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_string();
        if !text.is_empty() {
            return Some(text);
        }
        if exit_code == 0 || s(&c.spec, "/terminationMessagePolicy") != "FallbackToLogsOnError" {
            return None;
        }
        use futures_util::StreamExt;
        let mut logs = self.agent.runtime().logs(id, super::runtime::LogOptions { follow: false, tail_lines: Some(80), timestamps: false, since_seconds: None });
        let mut out = Vec::new();
        while let Some(Ok((_, chunk))) = logs.next().await {
            out.extend_from_slice(&chunk);
        }
        let start = out.len().saturating_sub(2048);
        Some(String::from_utf8_lossy(&out[start..]).to_string()).filter(|m| !m.is_empty())
    }

    /// Kubelet-style `/etc/hosts` and `/etc/resolv.conf` for the pod's
    /// containers (mounted by [`Self::container_spec`]). Docker's own would
    /// show its embedded DNS server (127.0.0.11) and miss the managed header.
    fn write_pod_files(&self, spec: &SandboxSpec, ip: Option<&str>, gateway: &str) {
        let _ = std::fs::create_dir_all(&self.dir);
        let mut hosts = String::from("# Kubernetes-managed hosts file.\n127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n");
        hosts.push_str("fe00::0\tip6-localnet\nfe00::0\tip6-mcastprefix\nfe00::1\tip6-allnodes\nfe00::2\tip6-allrouters\n");
        if let Some(ip) = ip {
            match &spec.fqdn {
                None => hosts.push_str(&format!("{ip}\t{}\n", spec.hostname)),
                Some(fqdn) => hosts.push_str(&format!("{ip}\t{fqdn}\t{}\n", spec.hostname)),
            }
        }
        let mut aliases = String::new();
        for entry in &spec.extra_hosts {
            if let Some((name, addr)) = entry.rsplit_once(':') {
                let addr = if addr == "host-gateway" { gateway } else { addr };
                let line = format!("{addr}\t{name}\n");
                if self.pod.pointer("/spec/hostAliases").and_then(Value::as_array).into_iter().flatten().any(|a| s(a, "/ip") == addr) {
                    aliases.push_str(&line);
                } else {
                    hosts.push_str(&line);
                }
            }
        }
        if !aliases.is_empty() {
            hosts.push_str("\n# Entries added by HostAliases.\n");
            hosts.push_str(&aliases);
        }
        let _ = std::fs::write(self.dir.join("etc-hosts"), hosts);
        if !spec.dns_servers.is_empty() || !spec.dns_search.is_empty() {
            let mut r = String::new();
            for ns in &spec.dns_servers {
                r.push_str(&format!("nameserver {ns}\n"));
            }
            if !spec.dns_search.is_empty() {
                r.push_str(&format!("search {}\n", spec.dns_search.join(" ")));
            }
            if !spec.dns_options.is_empty() {
                r.push_str(&format!("options {}\n", spec.dns_options.join(" ")));
            }
            let _ = std::fs::write(self.dir.join("resolv.conf"), r);
        }
    }

    fn succeeded(&self) -> bool {
        self.phase() == "Succeeded"
    }

    async fn run_sandbox(&mut self) -> anyhow::Result<SandboxInfo> {
        let mut labels = self.labels();
        labels.insert(LABEL_ROLE.into(), "sandbox".into());
        let endpoint = self.agent.api_endpoint();
        let api_host = endpoint.as_ref().map(|e| e.host.clone()).unwrap_or_else(|| "host-gateway".into());
        let mut extra_hosts: Vec<String> = ["kubernetes.default.svc", "kubernetes.default", "kubernetes", "kubernetes.default.svc.cluster.local"]
            .iter()
            .map(|h| format!("{h}:{api_host}"))
            .collect();
        for alias in self.pod.pointer("/spec/hostAliases").and_then(Value::as_array).into_iter().flatten() {
            let ip = s(alias, "/ip");
            let hosts: Vec<&str> = alias.get("hostnames").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            // One line per alias, `ip<TAB>name<TAB>name` as the kubelet writes
            // it; both runtimes write `ip<TAB>name` for each entry.
            if !hosts.is_empty() && !ip.is_empty() {
                extra_hosts.push(format!("{}:{ip}", hosts.join("\t")));
            }
        }
        let hostname = match s(&self.pod, "/spec/hostname") {
            "" => self.name.clone(),
            h => h.to_string(),
        };
        let hostname: String = hostname.chars().take(63).collect();
        let mut host_ports = Vec::new();
        let mut host_port_ips = Vec::new();
        for c in self.pod.pointer("/spec/containers").and_then(Value::as_array).into_iter().flatten() {
            for p in c.get("ports").and_then(Value::as_array).into_iter().flatten() {
                if let Some(hp) = p.get("hostPort").and_then(Value::as_u64).filter(|h| *h > 0) {
                    let cp = p.get("containerPort").and_then(Value::as_u64).unwrap_or(hp);
                    host_ports.push((cp as u16, hp as u16, p.get("protocol").and_then(Value::as_str).unwrap_or("TCP").to_string()));
                    host_port_ips.push(s(p, "/hostIP").to_string());
                }
            }
        }
        let cluster_dns = match endpoint.as_ref().filter(|e| e.cluster_dns) {
            None => ClusterDns::Off,
            Some(api) => match self.agent.resolve_host(&api.host).await {
                Some(ip) => ClusterDns::At(ip),
                None => ClusterDns::Unresolved(api.host.clone()),
            },
        };
        let PodDns { servers: dns_servers, search: dns_search, options: dns_options, kube_dns } = pod_dns(&self.pod, &self.ns, self.host_network(), &cluster_dns)?;
        if let Some(dns) = kube_dns {
            for name in ["kube-dns.kube-system.svc.cluster.local", "kube-dns.kube-system.svc", "kube-dns.kube-system"] {
                extra_hosts.push(format!("{name}:{dns}"));
            }
        }
        // The sandbox mounts the pod's runtime volumes to prepare them.
        let mut mounts = Vec::new();
        let mut fresh: Vec<String> = Vec::new();
        for (name, prepared) in self.volumes.iter().flatten() {
            if let Prepared::Named { volume, fresh: is_fresh, empty_dir } = prepared {
                let target = format!("/.litek8s/volumes/{name}");
                mounts.push(MountSpec { source: MountSource::Volume { name: volume.clone(), subpath: None }, target: target.clone(), read_only: false, propagation: Propagation::Private });
                if *is_fresh || *empty_dir {
                    fresh.push(target);
                }
            }
        }
        let spec = SandboxSpec {
            name: format!("k8s_POD_{}_{}_{}", self.name, self.ns, &self.uid[..8.min(self.uid.len())]),
            fqdn: match s(&self.pod, "/spec/subdomain") {
                "" => None,
                sub => Some(format!("{hostname}.{sub}.{}.svc.{}", self.ns, crate::kube::dns::DOMAIN)),
            },
            hostname,
            labels,
            host_network: self.host_network(),
            extra_hosts,
            host_ports,
            host_port_ips,
            dns_servers,
            dns_search,
            dns_options,
            mounts,
            sysctls: self
                .pod
                .pointer("/spec/securityContext/sysctls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|kv| (s(kv, "/name").to_string(), s(kv, "/value").to_string()))
                .filter(|(k, _)| !k.is_empty())
                .collect(),
        };
        let sandbox = self.agent.runtime().run_sandbox(&spec).await?;
        // The pod's NetworkPolicy chains exist before any container runs.
        if let (Some(np), Some(ip)) = (self.agent.netpol(), sandbox.ip.as_deref()) {
            if let Err(e) = np.register(&self.uid, ip).await {
                let _ = self.agent.runtime().remove(&sandbox.id).await;
                return Err(e.context("network policy"));
            }
        }
        self.agent.track_container(&sandbox.id, &self.uid);
        if !self.agent.runtime().writes_pod_files() && !spec.host_network {
            let gateway = self.agent.resolve_host("host-gateway").await.unwrap_or_default();
            self.write_pod_files(&spec, sandbox.ip.as_deref(), &gateway);
        }
        // emptyDir volumes are world-writable in Kubernetes, and fresh
        // persistent volumes start out that way too (like local-path).
        // Their subPaths are made when each container starts, after the
        // init containers that may have written them (container_spec).
        if !fresh.is_empty() {
            let _ = self.agent.runtime().prepare_sandbox_dirs(&sandbox.id, fresh, Vec::new()).await;
        }
        Ok(sandbox)
    }

    /// The pod's pull Secrets, read once (again after a failed pull, so one
    /// created or fixed since is used). Missing ones are skipped with the
    /// kubelet's warning.
    async fn pull_secrets(&mut self) -> &[Value] {
        if self.pull_secrets.is_none() {
            let mut found = Vec::new();
            let mut missing = Vec::new();
            for name in super::pull_secrets::names(&self.pod) {
                match self.agent.lookup_object("secrets", &self.ns, &name).await {
                    Some(secret) => found.push(secret),
                    None => missing.push(name),
                }
            }
            if !missing.is_empty() {
                let message = format!(
                    "Unable to retrieve some image pull secrets ({}); attempting to pull the image may not succeed.",
                    missing.join(", ")
                );
                self.agent.pod_event(&self.ns, &self.name, &self.uid, "Warning", "FailedToRetrieveImagePullSecret", message).await;
            }
            self.pull_secrets = Some(found);
        }
        self.pull_secrets.as_deref().unwrap_or_default()
    }

    /// Start (or restart) a container. Returns whether it is running.
    async fn start(&mut self, init: bool, i: usize) -> bool {
        let tx = self.tx.clone();
        let (image, always) = {
            let c = if init { &mut self.init[i] } else { &mut self.main[i] };
            // Once per start attempt, so the check is made again for every
            // (re)start of the container but not while its pull runs.
            let always = s(&c.spec, "/imagePullPolicy") == "Always" && c.pull_checked != Some(c.attempts);
            if always {
                c.pull_checked = Some(c.attempts);
            }
            (c.image().to_string(), always)
        };
        let auth = super::pull_secrets::credentials_for(&image, self.pull_secrets().await);
        match self.agent.image_ready(&image, always, auth, &tx) {
            Ok(true) => {}
            Ok(false) => {
                let c = if init { &mut self.init[i] } else { &mut self.main[i] };
                if !matches!(c.state, State::Terminated { .. }) {
                    c.state = State::Waiting { reason: "ContainerCreating".into(), message: Some(format!("Pulling image \"{image}\"")) };
                }
                return false;
            }
            Err(error) => {
                let c = if init { &mut self.init[i] } else { &mut self.main[i] };
                let reason = if matches!(&c.state, State::Waiting { reason, .. } if reason == "ErrImagePull" || reason == "ImagePullBackOff") {
                    "ImagePullBackOff"
                } else {
                    "ErrImagePull"
                };
                c.state = State::Waiting { reason: reason.into(), message: Some(error) };
                // The retry asks the registry again: a failed check must not
                // leave the container running an image pulled earlier.
                c.pull_checked = None;
                self.pull_secrets = None;
                self.wake_in(Duration::from_secs(10));
                return false;
            }
        }
        let spec = match self.container_spec(init, i).await {
            Ok(spec) => spec,
            Err(message) => {
                let c = if init { &mut self.init[i] } else { &mut self.main[i] };
                c.state = State::Waiting { reason: "CreateContainerConfigError".into(), message: Some(message) };
                self.wake_in(Duration::from_secs(3));
                return false;
            }
        };
        let sandbox = self.sandbox.as_ref().map(|s| s.id.clone()).unwrap_or_default();
        let result = self.agent.runtime().run_container(&sandbox, &spec).await;
        let uid = self.uid.clone();
        let c = if init { &mut self.init[i] } else { &mut self.main[i] };
        match result {
            Ok(id) => {
                if let Some(old) = c.previous_id.take() {
                    let rt = self.agent.runtime().clone();
                    self.agent.untrack_container(&old);
                    tokio::spawn(async move {
                        let _ = rt.remove(&old).await;
                    });
                }
                c.previous_id = c.id.take();
                c.attempts += 1;
                self.agent.track_container(&id, &uid);
                c.id = Some(id.clone());
                c.state = State::Running { started_at: now_str() };
                c.running_since = Some(Instant::now());
                c.next_start = None;
                c.ready = false;
                c.started = false;
                if let Ok(Some(info)) = self.agent.runtime().inspect(&id).await {
                    c.image_id = info.image_id;
                    if let Some(t) = info.started_at {
                        c.state = State::Running { started_at: normalize_time(&t) };
                    }
                    if !info.running {
                        // Exited before it was tracked: the runtime's exit
                        // event may have been missed, so handle it now (a
                        // second one for the same id is ignored).
                        let _ = self.tx.send(PodMsg::Died(id.clone()));
                    }
                }
                self.start_probes(init, i);
                self.post_start(init, i);
                true
            }
            Err(e) => {
                c.state = State::Waiting { reason: "CreateContainerError".into(), message: Some(format!("{e:#}")) };
                c.next_start = Some(Instant::now() + Duration::from_secs(5));
                self.wake_in(Duration::from_secs(5));
                false
            }
        }
    }

    /// Where a container's hooks and probes connect.
    fn hook_target(&self, c: &Container, id: &str) -> ProbeTarget {
        let rt = self.agent.runtime();
        ProbeTarget {
            container: c.name.clone(),
            container_id: id.to_string(),
            sandbox_id: self.sandbox.as_ref().map(|s| s.id.clone()).filter(|_| !rt.reaches_pods_directly()),
            host_network: self.host_network(),
            host: if self.host_network() { "127.0.0.1".to_string() } else { self.pod_ip() },
            ports: c
                .spec
                .get("ports")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| Some((s(p, "/name").to_string(), p.get("containerPort")?.as_u64()? as u16)))
                .collect(),
        }
    }

    /// Run the container's postStart hook; a failed hook kills the container.
    fn post_start(&self, init: bool, i: usize) {
        let c = if init { &self.init[i] } else { &self.main[i] };
        let (Some(hook), Some(id)) = (c.spec.pointer("/lifecycle/postStart").filter(|h| h.is_object()).cloned(), c.id.clone()) else {
            return;
        };
        let target = self.hook_target(c, &id);
        let rt = self.agent.runtime().clone();
        tokio::spawn(async move {
            let ok = tokio::time::timeout(Duration::from_secs(120), probe::run_handler(&*rt, &hook, &target)).await.unwrap_or(false);
            if !ok {
                let _ = rt.stop(&id, Duration::from_secs(2)).await;
            }
        });
    }

    fn start_probes(&mut self, init: bool, i: usize) {
        let host = if self.host_network() { "127.0.0.1".to_string() } else { self.pod_ip() };
        let rt = self.agent.runtime().clone();
        let tx = self.tx.clone();
        let sandbox_id = self.sandbox.as_ref().map(|s| s.id.clone());
        let host_network = self.host_network();
        let c = if init { &mut self.init[i] } else { &mut self.main[i] };
        c.stop_probes();
        let Some(id) = c.id.clone() else { return };
        let (started_tx, started_rx) = watch::channel(false);
        let ports: Vec<(String, u16)> = c
            .spec
            .get("ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| Some((s(p, "/name").to_string(), p.get("containerPort")?.as_u64()? as u16)))
            .collect();
        let probes = [
            (ProbeKind::Startup, "startupProbe"),
            (ProbeKind::Readiness, "readinessProbe"),
            (ProbeKind::Liveness, "livenessProbe"),
        ];
        // Plain init containers are not probed.
        if !c.init || c.sidecar {
            for (kind, field) in probes {
                if let Some(probe) = c.spec.get(field).filter(|p| p.is_object()) {
                    let target = ProbeTarget {
                        container: c.name.clone(),
                        container_id: id.clone(),
                        // Probes need the sandbox only to work around a node
                        // that cannot reach the pod.
                        sandbox_id: sandbox_id.clone().filter(|_| !rt.reaches_pods_directly()),
                        host_network,
                        host: host.clone(),
                        ports: ports.clone(),
                    };
                    c.probes.push(tokio::spawn(probe::run(rt.clone(), kind, probe.clone(), target, started_rx.clone(), tx.clone())));
                }
            }
        }
        if c.spec.get("startupProbe").is_none_or(|p| !p.is_object()) {
            c.started = true;
            let _ = started_tx.send(true);
        }
        if c.spec.get("readinessProbe").is_none_or(|p| !p.is_object()) {
            c.ready = c.started;
        }
        c.started_tx = Some(started_tx);
    }

    async fn on_probe(&mut self, r: ProbeResult) {
        let Some(c) = self
            .main
            .iter_mut()
            .chain(self.init.iter_mut())
            .find(|c| c.name == r.container && c.id.as_deref() == Some(r.container_id.as_str()))
        else {
            return;
        };
        let probe_field = match r.kind {
            ProbeKind::Startup => "startupProbe",
            ProbeKind::Readiness => "readinessProbe",
            ProbeKind::Liveness => "livenessProbe",
        };
        let probe = c.spec.get(probe_field).cloned().unwrap_or(Value::Null);
        let success_threshold = probe.get("successThreshold").and_then(Value::as_u64).unwrap_or(1).max(1) as u32;
        let failure_threshold = probe.get("failureThreshold").and_then(Value::as_u64).unwrap_or(3).max(1) as u32;
        let counter = c.counters.entry(r.kind).or_insert((0, 0));
        if r.ok {
            *counter = (counter.0 + 1, 0);
        } else {
            *counter = (0, counter.1 + 1);
        }
        let (succ, fail) = *counter;
        // (type, reason, message), sent once the container is no longer borrowed.
        let mut events: Vec<(&str, &str, String)> = Vec::new();
        if !r.ok {
            let running_for = c.running_since.map(|t| t.elapsed()).unwrap_or_default();
            if probe::report_failure(r.kind, c.ready, failure_threshold, running_for, &probe) {
                events.push(("Warning", "Unhealthy", format!("{} probe failed: {}", r.kind.title(), probe::describe(&probe))));
            }
        }
        match r.kind {
            ProbeKind::Readiness => {
                if succ >= success_threshold {
                    c.ready = true;
                } else if fail >= failure_threshold || (fail > 0 && !c.ready) {
                    c.ready = false;
                }
            }
            ProbeKind::Startup => {
                if r.ok && !c.started {
                    c.started = true;
                    if let Some(tx) = &c.started_tx {
                        let _ = tx.send(true);
                    }
                    if c.spec.get("readinessProbe").is_none_or(|p| !p.is_object()) {
                        c.ready = true;
                    }
                } else if !c.started && fail >= failure_threshold {
                    if let Some(id) = c.id.clone() {
                        events.push(("Normal", "Killing", format!("Container {} failed startup probe, will be restarted", c.name)));
                        c.stop_probes();
                        let grace = Duration::from_secs(probe.get("terminationGracePeriodSeconds").and_then(Value::as_u64).unwrap_or(2));
                        let rt = self.agent.runtime().clone();
                        tokio::spawn(async move { rt.stop(&id, grace).await });
                    }
                }
            }
            ProbeKind::Liveness => {
                if fail >= failure_threshold {
                    if let Some(id) = c.id.clone() {
                        events.push(("Normal", "Killing", format!("Container {} failed liveness probe, will be restarted", c.name)));
                        c.stop_probes();
                        c.ready = false;
                        let grace = Duration::from_secs(
                            s(&self.pod, "/spec/terminationGracePeriodSeconds").parse().ok().unwrap_or(2u64).min(10),
                        );
                        let rt = self.agent.runtime().clone();
                        tokio::spawn(async move { rt.stop(&id, grace).await });
                    }
                }
            }
        }
        for (event_type, reason, message) in events {
            self.agent.pod_event(&self.ns, &self.name, &self.uid, event_type, reason, message).await;
        }
    }

    async fn on_exit(&mut self, id: &str) {
        let info = self.agent.runtime().inspect(id).await.ok().flatten();
        if self.sandbox.as_ref().is_some_and(|s| s.id == id) {
            if self.sandbox_stopped {
                return;
            }
            // The sandbox died: recreate it and every container in it.
            self.agent.untrack_container(id);
            self.sandbox = None;
            for c in self.init.iter_mut().chain(self.main.iter_mut()) {
                if let Some(cid) = c.id.clone() {
                    if c.running() {
                        let _ = self.agent.runtime().stop(&cid, Duration::from_secs(1)).await;
                    }
                }
            }
            return;
        }
        let policy = self.restart_policy().to_string();
        let info = info.unwrap_or_default();
        let exit_code = info.exit_code.unwrap_or(137);
        let message = match self.main.iter().chain(self.init.iter()).find(|c| c.id.as_deref() == Some(id)) {
            Some(c) if c.running() => self.termination_message(c, id, exit_code).await,
            _ => None,
        };
        let Some(c) = self.main.iter_mut().chain(self.init.iter_mut()).find(|c| c.id.as_deref() == Some(id)) else {
            return;
        };
        if !c.running() {
            return;
        }
        let reason = if info.oom_killed {
            "OOMKilled"
        } else if exit_code == 0 {
            "Completed"
        } else {
            "Error"
        };
        let started_at = match &c.state {
            State::Running { started_at } => started_at.clone(),
            _ => now_str(),
        };
        c.stop_probes();
        c.ready = false;
        c.started = false;
        let terminated = State::Terminated {
            exit_code,
            reason: reason.into(),
            message: message.or_else(|| info.error.clone()),
            started_at,
            finished_at: info.finished_at.as_deref().map(normalize_time).unwrap_or_else(now_str),
            id: id.to_string(),
        };
        c.last_state = Some(terminated.clone());
        c.state = terminated;
        let restarts = if c.init && !c.sidecar {
            exit_code != 0 && policy != "Never"
        } else if c.sidecar {
            true
        } else {
            policy == "Always" || (policy == "OnFailure" && exit_code != 0)
        };
        if restarts {
            // Back off 0s, 10s, 20s, ... up to 5 minutes; a container that ran
            // for 10 minutes starts over.
            if c.running_since.is_some_and(|t| t.elapsed() > Duration::from_secs(600)) {
                c.backoff = Duration::ZERO;
            }
            let delay = c.backoff;
            c.backoff = if c.backoff.is_zero() { Duration::from_secs(10) } else { (c.backoff * 2).min(MAX_BACKOFF) };
            c.next_start = Some(Instant::now() + delay);
        }
        c.running_since = None;
    }

    /// Environment for a container: Kubernetes service variables, then
    /// `envFrom`, then `env` (with `$(VAR)` expansion).
    async fn container_env(&self, spec: &Value) -> Result<Vec<String>, String> {
        let link = self.agent.link().ok_or("not connected to the API server")?;
        let mut env: Vec<(String, String)> = Vec::new();
        let set = |env: &mut Vec<(String, String)>, k: String, v: String| {
            if let Some(slot) = env.iter_mut().find(|(n, _)| *n == k) {
                slot.1 = v;
            } else {
                env.push((k, v));
            }
        };
        if let Some(api) = self.agent.api_endpoint() {
            let host = "kubernetes.default.svc";
            let port = api.port.to_string();
            for (k, v) in [
                ("KUBERNETES_SERVICE_HOST", host.to_string()),
                ("KUBERNETES_SERVICE_PORT", port.clone()),
                ("KUBERNETES_SERVICE_PORT_HTTPS", port.clone()),
                ("KUBERNETES_PORT", format!("tcp://{host}:{port}")),
                (&format!("KUBERNETES_PORT_{port}_TCP"), format!("tcp://{host}:{port}")),
                (&format!("KUBERNETES_PORT_{port}_TCP_PROTO"), "tcp".into()),
                (&format!("KUBERNETES_PORT_{port}_TCP_PORT"), port.clone()),
                (&format!("KUBERNETES_PORT_{port}_TCP_ADDR"), host.to_string()),
            ] {
                set(&mut env, k.to_string(), v);
            }
        }
        // Docker-link style variables for the namespace's Services.
        if self.pod.pointer("/spec/enableServiceLinks").and_then(Value::as_bool) != Some(false) {
            for svc in self.agent.service_proxy().namespace_services(&self.ns) {
                let ip = s(&svc, "/spec/clusterIP");
                // The API server's own variables (set above) name a host pods
                // always reach, not its ClusterIP.
                if ip.is_empty() || ip == "None" || (self.ns == "default" && s(&svc, "/metadata/name") == "kubernetes") {
                    continue;
                }
                let prefix = s(&svc, "/metadata/name").to_uppercase().replace('-', "_");
                let ports: Vec<&Value> = svc.pointer("/spec/ports").and_then(Value::as_array).into_iter().flatten().collect();
                let Some(first) = ports.first() else { continue };
                let first_port = first.get("port").and_then(Value::as_u64).unwrap_or(0);
                let proto_of = |p: &Value| match s(p, "/protocol") {
                    "" => "tcp".to_string(),
                    other => other.to_lowercase(),
                };
                set(&mut env, format!("{prefix}_SERVICE_HOST"), ip.to_string());
                set(&mut env, format!("{prefix}_SERVICE_PORT"), first_port.to_string());
                set(&mut env, format!("{prefix}_PORT"), format!("{}://{ip}:{first_port}", proto_of(first)));
                for p in &ports {
                    let port = p.get("port").and_then(Value::as_u64).unwrap_or(0);
                    let proto = proto_of(p);
                    if !s(p, "/name").is_empty() {
                        set(&mut env, format!("{prefix}_SERVICE_PORT_{}", s(p, "/name").to_uppercase().replace('-', "_")), port.to_string());
                    }
                    let base = format!("{prefix}_PORT_{port}_{}", proto.to_uppercase());
                    set(&mut env, base.clone(), format!("{proto}://{ip}:{port}"));
                    set(&mut env, format!("{base}_PROTO"), proto.clone());
                    set(&mut env, format!("{base}_PORT"), port.to_string());
                    set(&mut env, format!("{base}_ADDR"), ip.to_string());
                }
            }
        }
        let b64 = base64::engine::general_purpose::STANDARD;
        let decode = |v: &Value| -> String {
            let raw = v.as_str().unwrap_or_default();
            b64.decode(raw).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
        };
        for from in spec.get("envFrom").and_then(Value::as_array).into_iter().flatten() {
            let prefix = s(from, "/prefix");
            let (resource, name, optional) = if let Some(r) = from.get("configMapRef") {
                ("configmaps", s(r, "/name"), r.get("optional").and_then(Value::as_bool) == Some(true))
            } else if let Some(r) = from.get("secretRef") {
                ("secrets", s(r, "/name"), r.get("optional").and_then(Value::as_bool) == Some(true))
            } else {
                continue;
            };
            match link.get(resource, &self.ns, name).await.map_err(|e| e.to_string())? {
                Some(obj) => {
                    for (k, v) in obj.get("data").and_then(Value::as_object).into_iter().flatten() {
                        let value = if resource == "secrets" { decode(v) } else { v.as_str().unwrap_or_default().to_string() };
                        set(&mut env, format!("{prefix}{k}"), value);
                    }
                }
                None if optional => {}
                None => return Err(format!("{} \"{name}\" not found", &resource[..resource.len() - 1])),
            }
        }
        let pod_ip = self.pod_ip();
        let host_ip = self.agent.config().node_ip.clone();
        for e in spec.get("env").and_then(Value::as_array).into_iter().flatten() {
            let name = s(e, "/name").to_string();
            let value = if let Some(v) = e.get("value").and_then(Value::as_str) {
                expand(v, &env)
            } else if let Some(from) = e.get("valueFrom") {
                if let Some(f) = from.pointer("/fieldRef/fieldPath").and_then(Value::as_str) {
                    volumes::field_ref(&self.pod, f, &pod_ip, &host_ip).unwrap_or_default()
                } else if let Some(r) = from.get("resourceFieldRef") {
                    let cname = match s(r, "/containerName") {
                        "" => s(spec, "/name"),
                        n => n,
                    };
                    volumes::resource_ref(&self.pod, cname, s(r, "/resource"), r.get("divisor"), &self.node)
                } else {
                    let (resource, r) = match (from.get("configMapKeyRef"), from.get("secretKeyRef")) {
                        (Some(r), _) => ("configmaps", r),
                        (_, Some(r)) => ("secrets", r),
                        _ => continue,
                    };
                    let optional = r.get("optional").and_then(Value::as_bool) == Some(true);
                    let (obj_name, key) = (s(r, "/name"), s(r, "/key"));
                    let obj = link.get(resource, &self.ns, obj_name).await.map_err(|e| e.to_string())?;
                    let value = obj.as_ref().and_then(|o| o.pointer(&format!("/data/{}", key.replace('~', "~0").replace('/', "~1"))));
                    match value {
                        Some(v) if resource == "secrets" => decode(v),
                        Some(v) => v.as_str().unwrap_or_default().to_string(),
                        None if optional => continue,
                        None if obj.is_none() => return Err(format!("{} \"{obj_name}\" not found", &resource[..resource.len() - 1])),
                        None => return Err(format!("couldn't find key {key} in {} {}/{obj_name}", &resource[..resource.len() - 1], self.ns)),
                    }
                }
            } else {
                String::new()
            };
            set(&mut env, name, value);
        }
        Ok(env.into_iter().map(|(k, v)| format!("{k}={v}")).collect())
    }

    async fn container_spec(&self, init: bool, i: usize) -> Result<ContainerSpec, String> {
        let c = if init { &self.init[i] } else { &self.main[i] };
        let spec = &c.spec;
        let env = self.container_env(spec).await?;
        let env_pairs: Vec<(String, String)> = env
            .iter()
            .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
            .collect();
        let strings = |field: &str| -> Option<Vec<String>> {
            spec.get(field)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(|x| expand(x, &env_pairs)).collect())
        };
        let mut mounts = Vec::new();
        let volumes = self.volumes.as_ref();
        for m in spec.get("volumeMounts").and_then(Value::as_array).into_iter().flatten() {
            let vname = s(m, "/name");
            let target = s(m, "/mountPath").to_string();
            let read_only = m.get("readOnly").and_then(Value::as_bool) == Some(true);
            let from_expr = m.get("subPathExpr").and_then(Value::as_str).filter(|e| !e.is_empty());
            let sub = match from_expr {
                Some(expr) => {
                    if expr.contains('`') {
                        return Err(format!("failed to prepare subPath for volumeMount \"{vname}\" of container \"{}\": subpath may not contain backticks", c.name));
                    }
                    expand(expr, &env_pairs)
                }
                None => s(m, "/subPath").to_string(),
            };
            if from_expr.is_some() && (sub.starts_with('/') || sub.split('/').any(|p| p == "..")) {
                return Err(format!("failed to prepare subPath for volumeMount \"{vname}\" of container \"{}\": subPath {sub:?} must be a relative path without \"..\"", c.name));
            }
            let sub = sub.trim_matches('/').to_string();
            let Some(prepared) = volumes.and_then(|v| v.get(vname)) else {
                return Err(format!("volume \"{vname}\" not found"));
            };
            let source = match prepared {
                Prepared::Dir(dir) => {
                    let path = if sub.is_empty() { dir.clone() } else { dir.join(&sub) };
                    if from_expr.is_some() {
                        let _ = std::fs::create_dir_all(&path);
                    }
                    MountSource::Bind(path.to_string_lossy().to_string())
                }
                Prepared::Named { volume, .. } => {
                    // A missing subPath is made now, when the container
                    // starts (as the kubelet does): one an init container
                    // wrote, a file included, is used as it is.
                    if !sub.is_empty() && !sub.split('/').any(|p| p == "..") {
                        if let Some(sb) = self.sandbox.as_ref() {
                            let _ = self.agent.runtime().prepare_sandbox_dirs(&sb.id, Vec::new(), vec![format!("/.litek8s/volumes/{vname}/{sub}")]).await;
                        }
                    }
                    MountSource::Volume { name: volume.clone(), subpath: (!sub.is_empty()).then_some(sub.clone()) }
                }
                Prepared::HostPath(path) => {
                    let p = if sub.is_empty() { path.clone() } else { format!("{}/{sub}", path.trim_end_matches('/')) };
                    MountSource::Bind(p)
                }
            };
            // configMap, secret, downwardAPI and projected volumes are the
            // agent's files on the node: always read-only, as in Kubernetes
            // (CVE-2017-1002102), so a container cannot plant symlinks the
            // agent's updates or another container's subPath would follow.
            let read_only = read_only || matches!(prepared, Prepared::Dir(_));
            let propagation = Propagation::parse(s(m, "/mountPropagation"));
            mounts.push(MountSpec { source, target, read_only, propagation });
        }
        // The termination message file, read back when the container exits.
        if let Some(path) = self.termination_file(c) {
            let target = match s(spec, "/terminationMessagePath") {
                "" => "/dev/termination-log".to_string(),
                t => t.to_string(),
            };
            if !mounts.iter().any(|m: &MountSpec| m.target == target) {
                mounts.push(MountSpec { source: MountSource::Bind(path.to_string_lossy().to_string()), target, read_only: false, propagation: Propagation::Private });
            }
        }
        for (file, target) in [("etc-hosts", "/etc/hosts"), ("resolv.conf", "/etc/resolv.conf")] {
            let path = self.dir.join(file);
            if path.exists() && !mounts.iter().any(|m: &MountSpec| m.target == target) {
                mounts.push(MountSpec { source: MountSource::Bind(path.to_string_lossy().to_string()), target: target.into(), read_only: false, propagation: Propagation::Private });
            }
        }
        let security = spec.get("securityContext").cloned().unwrap_or(Value::Null);
        let pod_security = self.pod.pointer("/spec/securityContext").cloned().unwrap_or(Value::Null);
        let user = security
            .get("runAsUser")
            .or_else(|| pod_security.get("runAsUser"))
            .and_then(Value::as_i64)
            .map(|u| {
                match security.get("runAsGroup").or_else(|| pod_security.get("runAsGroup")).and_then(Value::as_i64) {
                    Some(g) => format!("{u}:{g}"),
                    None => u.to_string(),
                }
            });
        let caps = |field: &str| -> Vec<String> {
            security
                .pointer(&format!("/capabilities/{field}"))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default()
        };
        let limit = |res: &str| spec.pointer(&format!("/resources/limits/{res}")).and_then(quantity::milli_of);
        let seccomp = |sc: &Value| sc.pointer("/seccompProfile/type").and_then(Value::as_str).map(str::to_string);
        let seccomp_type = seccomp(&security).or_else(|| seccomp(&pod_security));
        let mut supplemental_groups: Vec<u32> = pod_security
            .get("supplementalGroups")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_u64).map(|g| g as u32).collect())
            .unwrap_or_default();
        if let Some(g) = pod_security.get("fsGroup").and_then(Value::as_u64) {
            if !supplemental_groups.contains(&(g as u32)) {
                supplemental_groups.push(g as u32);
            }
        }
        let cdi_devices = self.cdi_devices(init, i)?;
        let mut labels = self.labels();
        labels.insert(LABEL_CONTAINER.into(), c.name.clone());
        labels.insert(LABEL_ATTEMPT.into(), c.attempts.to_string());
        labels.insert(LABEL_HASH.into(), Self::container_hash(spec));
        labels.insert(LABEL_ROLE.into(), if init { "init" } else { "container" }.into());
        if let Some(pod_labels) = self.pod.pointer("/metadata/labels").filter(|l| l.as_object().is_some_and(|o| !o.is_empty())) {
            labels.insert(crate::obs::logs::LABEL_POD_LABELS.into(), pod_labels.to_string());
        }
        Ok(ContainerSpec {
            name: self.container_name(c),
            image: c.image().to_string(),
            entrypoint: strings("command"),
            cmd: strings("args"),
            env,
            working_dir: spec.get("workingDir").and_then(Value::as_str).filter(|w| !w.is_empty()).map(str::to_string),
            user,
            labels,
            mounts,
            tty: spec.get("tty").and_then(Value::as_bool) == Some(true),
            stdin: spec.get("stdin").and_then(Value::as_bool) == Some(true),
            privileged: security.get("privileged").and_then(Value::as_bool) == Some(true),
            cap_add: caps("add"),
            cap_drop: caps("drop"),
            read_only_rootfs: security.get("readOnlyRootFilesystem").and_then(Value::as_bool) == Some(true),
            memory_limit: limit("memory").map(|m| (m / 1000) as i64).filter(|m| *m >= 6 * 1024 * 1024),
            nano_cpus: limit("cpu").map(|m| (m * 1_000_000) as i64),
            cpu_request_milli: spec
                .pointer("/resources/requests/cpu")
                .or_else(|| spec.pointer("/resources/limits/cpu"))
                .and_then(quantity::milli_of)
                .map(|m| m as i64),
            no_new_privileges: security.get("allowPrivilegeEscalation").and_then(Value::as_bool) == Some(false),
            seccomp_unconfined: seccomp_type.as_deref() == Some("Unconfined"),
            seccomp_strict: self.untrusted(),
            apparmor_profile: {
                let profile = |sc: &Value| sc.get("appArmorProfile").filter(|p| p.is_object()).cloned();
                profile(&security).or_else(|| profile(&pod_security)).and_then(|p| match p.get("type").and_then(Value::as_str) {
                    Some("RuntimeDefault") => Some(super::runtime::APPARMOR_DEFAULT.to_string()),
                    Some("Localhost") => p.get("localhostProfile").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_string),
                    _ => None,
                })
            },
            run_as_non_root: security.get("runAsNonRoot").or_else(|| pod_security.get("runAsNonRoot")).and_then(Value::as_bool) == Some(true),
            pids_limit: self
                .pod
                .pointer("/metadata/annotations")
                .and_then(|a| a.get(crate::kube::podsecurity::PIDS_LIMIT))
                .and_then(Value::as_str)
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|n| *n > 0),
            supplemental_groups,
            // Namespaced sysctls belong to the sandbox's network namespace,
            // which joined containers cannot set; they are skipped.
            sysctls: HashMap::new(),
            share_process_namespace: self.pod.pointer("/spec/shareProcessNamespace").and_then(Value::as_bool) == Some(true),
            host_pid: self.pod.pointer("/spec/hostPID").and_then(Value::as_bool) == Some(true),
            cdi_devices,
        })
    }

    /// The pod is of an untrusted namespace (the API server's annotation).
    fn untrusted(&self) -> bool {
        use crate::kube::podsecurity::{ISOLATION, UNTRUSTED};
        self.pod.pointer("/metadata/annotations").and_then(|a| a.get(ISOLATION)).and_then(Value::as_str) == Some(UNTRUSTED)
    }

    /// The CDI devices (GPUs...) the container gets for the node's CDI
    /// resources in its limits: its share of what the pod holds.
    fn cdi_devices(&self, init: bool, i: usize) -> Result<Vec<String>, String> {
        let devices = &self.agent.config().devices;
        let provides = |r: &str| devices.provides(r);
        let wants = |cs: &[Container]| -> Vec<_> { cs.iter().map(|c| cdi::container_requests(&c.spec, &provides)).collect() };
        let (init_wants, main_wants) = (wants(&self.init), wants(&self.main));
        let mine = if init { &init_wants[i] } else { &main_wants[i] };
        if mine.is_empty() {
            return Ok(Vec::new());
        }
        let live = |uid: &str| self.agent.has_worker(uid);
        let mut held = std::collections::BTreeMap::new();
        for (kind, n) in cdi::pod_totals(&init_wants, &main_wants) {
            let names = devices.allocate(&self.uid, &kind, n, &live).map_err(|e| format!("{e:#}"))?;
            held.insert(kind, names);
        }
        Ok(cdi::container_devices(&held, &main_wants, init, i, mine))
    }

    fn phase(&self) -> &'static str {
        if self.failed.is_some() {
            return "Failed";
        }
        if !self.initialized {
            return "Pending";
        }
        let policy = self.restart_policy();
        let regular = || self.main.iter().filter(|c| !c.ephemeral);
        let all_done = regular().next().is_some()
            && regular().all(|c| match c.exit_code() {
                Some(code) => !(policy == "Always" || (policy == "OnFailure" && code != 0)),
                None => false,
            });
        if all_done {
            return if regular().all(|c| c.exit_code() == Some(0)) { "Succeeded" } else { "Failed" };
        }
        // The kubelet publishes a new pod's status after its first sync,
        // which pulls every image: while one is still being pulled for the
        // first time, the pod is Pending even if others already started.
        let first_pull = |c: &Container| c.attempts == 0 && matches!(&c.state, State::Waiting { reason, .. } if reason == "ContainerCreating");
        if regular().any(first_pull) {
            return "Pending";
        }
        if regular().any(|c| c.running() || c.exit_code().is_some()) {
            "Running"
        } else {
            "Pending"
        }
    }

    fn container_status(&self, c: &Container) -> Value {
        let render = |state: &State| -> Value {
            match state {
                State::Waiting { reason, message } => {
                    let mut w = json!({"reason": reason});
                    if let Some(m) = message {
                        w["message"] = json!(m);
                    }
                    json!({"waiting": w})
                }
                State::Running { started_at } => json!({"running": {"startedAt": started_at}}),
                State::Terminated { exit_code, reason, message, started_at, finished_at, id } => {
                    let mut t = json!({"exitCode": exit_code, "reason": reason, "startedAt": started_at, "finishedAt": finished_at});
                    if !id.is_empty() {
                        t["containerID"] = json!(format!("{}://{id}", self.agent.runtime().scheme()));
                    }
                    if let Some(m) = message {
                        t["message"] = json!(m);
                    }
                    json!({"terminated": t})
                }
            }
        };
        // A container waiting to be restarted shows CrashLoopBackOff, with
        // the exit as its last state.
        let state = match (&c.state, c.next_start) {
            (State::Terminated { .. }, Some(t)) if t > Instant::now() => State::Waiting {
                reason: "CrashLoopBackOff".into(),
                message: Some(format!(
                    "back-off {}s restarting failed container={} pod={}_{}({})",
                    (c.backoff.as_secs() / 2).max(10),
                    c.name,
                    self.name,
                    self.ns,
                    self.uid
                )),
            },
            (s, _) => s.clone(),
        };
        let state = match (&state, &self.blocked) {
            (State::Waiting { .. }, Some((reason, message))) if c.id.is_none() => {
                State::Waiting { reason: reason.clone(), message: Some(message.clone()) }
            }
            (State::Waiting { .. }, None) if !c.init && !self.initialized => {
                State::Waiting { reason: "PodInitializing".into(), message: None }
            }
            (State::Waiting { reason, .. }, None) if init_shows_initializing(c.init, reason) => {
                State::Waiting { reason: "PodInitializing".into(), message: None }
            }
            _ => state,
        };
        let last_state = match (&c.last_state, &state) {
            (Some(last), State::Waiting { .. } | State::Running { .. }) => render(last),
            _ => json!({}),
        };
        let mut status = json!({
            "name": c.name,
            "image": c.image(),
            "imageID": c.image_id,
            // A plain init container that completed counts as ready.
            "ready": (c.ready && c.running()) || (c.init && !c.sidecar && c.exit_code() == Some(0)),
            "started": c.running() && c.started,
            "restartCount": c.attempts.saturating_sub(1),
            "state": render(&state),
            "lastState": last_state,
        });
        if let Some(id) = &c.id {
            status["containerID"] = json!(format!("{}://{id}", self.agent.runtime().scheme()));
        }
        status
    }

    fn condition_msg(&mut self, type_: &str, ok: bool, reason: Option<&str>, message: Option<String>) -> Value {
        let mut c = self.condition(type_, ok, reason);
        if let (Some(m), false) = (message, ok) {
            c["message"] = json!(m);
        }
        c
    }

    fn condition(&mut self, type_: &str, ok: bool, reason: Option<&str>) -> Value {
        let status = if ok { "True" } else { "False" };
        let entry = self
            .condition_times
            .entry(type_.to_string())
            .or_insert_with(|| (status.to_string(), now_str()));
        if entry.0 != status {
            *entry = (status.to_string(), now_str());
        }
        let mut c = json!({"type": type_, "status": status, "lastProbeTime": null, "lastTransitionTime": entry.1});
        if let (Some(r), false) = (reason, ok) {
            c["reason"] = json!(r);
        }
        c
    }

    fn status(&mut self) -> Value {
        let phase = self.phase();
        let terminal = matches!(phase, "Succeeded" | "Failed");
        let main_ready = self.main.iter().any(|c| !c.ephemeral)
            && self.main.iter().filter(|c| !c.ephemeral).all(|c| c.ready && c.running())
            && self.init.iter().filter(|c| c.sidecar).all(|c| c.ready && c.running());
        let containers_ready = main_ready && !terminal;
        let sandbox_ok = self.sandbox.is_some() && !terminal;
        let initialized = self.initialized;
        let incomplete: Vec<String> = self
            .init
            .iter()
            .filter(|c| if c.sidecar { !c.started } else { c.exit_code() != Some(0) })
            .map(|c| c.name.clone())
            .collect();
        let unready: Vec<String> = self
            .init
            .iter()
            .filter(|c| c.sidecar)
            .chain(self.main.iter().filter(|c| !c.ephemeral))
            .filter(|c| !(c.ready && c.running()))
            .map(|c| c.name.clone())
            .collect();
        let list = |what: &str, names: &[String]| (!names.is_empty()).then(|| format!("containers with {what} status: [{}]", names.join(" ")));
        let not_ready = if terminal { "PodCompleted" } else { "ContainersNotReady" };
        let unready_msg = list("unready", &unready);
        let conditions = vec![
            self.condition("PodReadyToStartContainers", sandbox_ok, None),
            self.condition_msg("Initialized", initialized, Some("ContainersNotInitialized"), list("incomplete", &incomplete)),
            self.condition_msg("Ready", containers_ready, Some(not_ready), unready_msg.clone()),
            self.condition_msg("ContainersReady", containers_ready, Some(not_ready), unready_msg),
        ];
        let pod_ip = self.pod_ip();
        let host_ip = self.agent.config().node_ip.clone();
        let mut status = json!({
            "phase": phase,
            "conditions": conditions,
            "hostIP": host_ip,
            "hostIPs": [{"ip": host_ip}],
            "startTime": self.start_time,
            "containerStatuses": self.main.iter().filter(|c| !c.ephemeral).map(|c| self.container_status(c)).collect::<Vec<_>>(),
        });
        if self.main.iter().any(|c| c.ephemeral) {
            status["ephemeralContainerStatuses"] = json!(self.main.iter().filter(|c| c.ephemeral).map(|c| self.container_status(c)).collect::<Vec<_>>());
        }
        if !self.init.is_empty() {
            status["initContainerStatuses"] = json!(self.init.iter().map(|c| self.container_status(c)).collect::<Vec<_>>());
        }
        if !pod_ip.is_empty() {
            status["podIP"] = json!(pod_ip);
            status["podIPs"] = json!([{"ip": pod_ip}]);
        }
        if let Some((reason, message)) = &self.failed {
            status["message"] = json!(message);
            if reason != "Failed" {
                status["reason"] = json!(reason);
            }
        }
        status
    }

    async fn report(&mut self) {
        let status = self.status();
        // A finished pod runs nothing again, and the scheduler no longer
        // counts its requests: its devices are free for the next one.
        if matches!(status["phase"].as_str(), Some("Succeeded" | "Failed")) {
            self.agent.config().devices.release(&self.uid);
        }
        if self.last_sent.as_ref() == Some(&status) {
            return;
        }
        let Some(link) = self.agent.link() else { return };
        let msg = Message::PodStatus { namespace: self.ns.clone(), name: self.name.clone(), uid: self.uid.clone(), status: status.clone() };
        if link.send(msg).await {
            self.last_sent = Some(status);
        }
    }

    fn publish_view(&self) {
        let mut view = PodView {
            namespace: self.ns.clone(),
            name: self.name.clone(),
            ip: Some(self.pod_ip()).filter(|ip| !ip.is_empty()),
            sandbox: self.sandbox.as_ref().map(|s| s.id.clone()),
            containers: HashMap::new(),
            labels: self
                .pod
                .pointer("/metadata/labels")
                .and_then(Value::as_object)
                .map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
                .unwrap_or_default(),
            images: HashMap::new(),
        };
        for c in self.main.iter().chain(self.init.iter()) {
            view.containers.insert(c.name.clone(), (c.id.clone(), c.previous_id.clone()));
            view.images.insert(c.name.clone(), c.image().to_string());
        }
        self.agent.set_view(&self.uid, view);
    }

    /// Stop and remove everything the pod had on this node.
    /// Pod certificates: renew the ones due (`podcert::ensure` asks for a
    /// new one from `beginRefreshAt` on and looks at pending requests),
    /// rewriting the volumes, and wake up for the next one.
    async fn refresh_certificates(&mut self) {
        if self.volumes.is_none() {
            return;
        }
        let now = chrono::Utc::now().timestamp();
        let Some(due) = podcert::next_due(&self.dir) else { return };
        if now >= due || std::mem::take(&mut self.certs_due_now) {
            if let Ok(v) = self.agent.prepare_volumes(&self.pod, &self.dir, &self.node).await {
                self.volumes = Some(v);
            }
        }
        if let Some(due) = podcert::next_due(&self.dir) {
            self.wake_in(Duration::from_secs((due - now).clamp(1, 3600) as u64));
        }
    }

    async fn teardown(&mut self) {
        let grace = self
            .pod
            .pointer("/metadata/deletionGracePeriodSeconds")
            .or_else(|| self.pod.pointer("/spec/terminationGracePeriodSeconds"))
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .min(30);
        let rt = self.agent.runtime().clone();
        // preStop hooks of running containers, within the grace period.
        let hooks: Vec<_> = self
            .main
            .iter()
            .chain(self.init.iter())
            .filter(|c| c.running())
            .filter_map(|c| {
                let hook = c.spec.pointer("/lifecycle/preStop").filter(|h| h.is_object())?.clone();
                let target = self.hook_target(c, c.id.as_deref()?);
                let rt = rt.clone();
                Some(tokio::spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(grace.max(1)), probe::run_handler(&*rt, &hook, &target)).await;
                }))
            })
            .collect();
        for h in hooks {
            let _ = h.await;
        }
        let mut ids = Vec::new();
        for c in self.main.iter_mut().chain(self.init.iter_mut()) {
            c.stop_probes();
            ids.extend(c.id.take());
            ids.extend(c.previous_id.take());
        }
        let stops: Vec<_> = ids
            .iter()
            .map(|id| {
                let rt = rt.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let _ = rt.stop(&id, Duration::from_secs(grace)).await;
                    let _ = rt.remove(&id).await;
                })
            })
            .collect();
        for s in stops {
            let _ = s.await;
        }
        for id in &ids {
            self.agent.untrack_container(id);
        }
        if let Some(np) = self.agent.netpol() {
            // Before the address is released and given to another pod.
            np.unregister(&self.uid);
        }
        if let Some(sb) = self.sandbox.take() {
            let _ = rt.remove(&sb.id).await;
            self.agent.untrack_container(&sb.id);
        }
        for (_, prepared) in self.volumes.take().into_iter().flatten() {
            if let Prepared::Named { volume, empty_dir: true, .. } = prepared {
                let _ = rt.remove_volume(&volume).await;
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Docker reports nanosecond RFC 3339 times; Kubernetes uses seconds.
fn normalize_time(t: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(t)
        .map(|d| d.with_timezone(&chrono::Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|_| now_str())
}

/// Expand `$(VAR)` references; `$$` escapes a dollar sign.
fn expand(input: &str, env: &[(String, String)]) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        if let Some(stripped) = after.strip_prefix('$') {
            out.push('$');
            rest = stripped;
        } else if let Some(inner) = after.strip_prefix('(') {
            match inner.find(')') {
                Some(end) => {
                    let name = &inner[..end];
                    match env.iter().rev().find(|(k, _)| k == name) {
                        Some((_, v)) => out.push_str(v),
                        None => {
                            out.push_str("$(");
                            out.push_str(name);
                            out.push(')');
                        }
                    }
                    rest = &inner[end + 1..];
                }
                None => {
                    out.push('$');
                    rest = after;
                }
            }
        } else {
            out.push('$');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// The cluster DNS as the server described it to this node.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ClusterDns {
    /// The server serves none: ClusterFirst falls back to the node's
    /// resolver, as the kubelet does without `clusterDNS`.
    Off,
    At(String),
    /// Served, but its address does not resolve here (yet).
    Unresolved(String),
}

/// A pod's resolver: nameservers, search domains, options, and the address
/// `kube-dns` names stand for. Empty: the runtime gives the node's own.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PodDns {
    pub servers: Vec<String>,
    pub search: Vec<String>,
    pub options: Vec<String>,
    pub kube_dns: Option<String>,
}

/// What the kubelet puts in a pod's resolv.conf for its `dnsPolicy` and
/// `dnsConfig`. With a cluster DNS, ClusterFirst gets that server alone and
/// never the node's resolvers too: cluster names must not leak to the
/// Internet when the cluster DNS does not answer (a public resolver answers
/// `web` with 127.0.53.53).
pub(crate) fn pod_dns(pod: &Value, ns: &str, host_network: bool, cluster: &ClusterDns) -> anyhow::Result<PodDns> {
    let mut out = PodDns::default();
    let policy = s(pod, "/spec/dnsPolicy");
    let cluster_first = policy == "ClusterFirstWithHostNet" || (policy != "Default" && policy != "None" && !host_network);
    if cluster_first {
        match cluster {
            ClusterDns::Off => {}
            ClusterDns::Unresolved(host) => anyhow::bail!("the cluster DNS address {host} does not resolve on this node"),
            ClusterDns::At(dns) => {
                out.servers.push(dns.clone());
                let domain = crate::kube::dns::DOMAIN;
                out.search.extend([format!("{ns}.svc.{domain}"), format!("svc.{domain}"), domain.to_string()]);
                out.options.push("ndots:5".to_string());
                out.kube_dns = Some(dns.clone());
            }
        }
    }
    if policy == "None" {
        for n in pod.pointer("/spec/dnsConfig/nameservers").and_then(Value::as_array).into_iter().flatten() {
            out.servers.extend(n.as_str().map(str::to_string));
        }
    }
    for sr in pod.pointer("/spec/dnsConfig/searches").and_then(Value::as_array).into_iter().flatten() {
        out.search.extend(sr.as_str().map(str::to_string));
    }
    for opt in pod.pointer("/spec/dnsConfig/options").and_then(Value::as_array).into_iter().flatten() {
        let name = s(opt, "/name");
        let entry = match opt.get("value").and_then(Value::as_str) {
            Some(v) if !v.is_empty() => format!("{name}:{v}"),
            _ => name.to_string(),
        };
        let key = entry.split(':').next().unwrap_or_default().to_string();
        out.options.retain(|o| o.split(':').next() != Some(key.as_str()));
        out.options.push(entry);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_containers_pulling_their_image_show_pod_initializing() {
        assert!(init_shows_initializing(true, "ContainerCreating"));
        assert!(!init_shows_initializing(true, "ErrImagePull"));
        assert!(!init_shows_initializing(true, "ImagePullBackOff"));
        assert!(!init_shows_initializing(false, "ContainerCreating"), "app containers show ContainerCreating");
    }

    #[test]
    fn cluster_first_gets_the_cluster_dns_alone() {
        let pod = json!({"spec": {"containers": []}});
        let dns = pod_dns(&pod, "web", false, &ClusterDns::At("10.42.0.1".into())).unwrap();
        assert_eq!(dns.servers, vec!["10.42.0.1".to_string()]);
        assert_eq!(dns.search, vec!["web.svc.cluster.local", "svc.cluster.local", "cluster.local"]);
        assert_eq!(dns.options, vec!["ndots:5"]);
        assert_eq!(dns.kube_dns.as_deref(), Some("10.42.0.1"));
        // Not resolvable yet: the sandbox fails (and is retried) rather than
        // getting the node's resolvers.
        assert!(pod_dns(&pod, "web", false, &ClusterDns::Unresolved("host-gateway".into())).is_err());
        // No cluster DNS at all: the node's resolver, as the kubelet does.
        assert_eq!(pod_dns(&pod, "web", false, &ClusterDns::Off).unwrap(), PodDns::default());
        // Host network: Default unless ClusterFirstWithHostNet.
        assert!(pod_dns(&pod, "web", true, &ClusterDns::At("10.42.0.1".into())).unwrap().servers.is_empty());
        let hostnet = json!({"spec": {"dnsPolicy": "ClusterFirstWithHostNet"}});
        assert_eq!(pod_dns(&hostnet, "web", true, &ClusterDns::At("10.42.0.1".into())).unwrap().servers, vec!["10.42.0.1".to_string()]);
    }

    #[test]
    fn dns_policies_and_config() {
        let at = ClusterDns::At("10.42.0.1".into());
        let default = json!({"spec": {"dnsPolicy": "Default"}});
        assert_eq!(pod_dns(&default, "web", false, &at).unwrap(), PodDns::default());
        let none = json!({"spec": {"dnsPolicy": "None", "dnsConfig": {"nameservers": ["1.1.1.1"], "searches": ["example.com"], "options": [{"name": "ndots", "value": "2"}, {"name": "edns0"}]}}});
        let dns = pod_dns(&none, "web", false, &at).unwrap();
        assert_eq!(dns.servers, vec!["1.1.1.1".to_string()]);
        assert_eq!(dns.search, vec!["example.com".to_string()]);
        assert_eq!(dns.options, vec!["ndots:2".to_string(), "edns0".to_string()]);
        assert_eq!(dns.kube_dns, None);
        // dnsConfig options override the cluster default (ndots).
        let tuned = json!({"spec": {"dnsConfig": {"options": [{"name": "ndots", "value": "1"}]}}});
        assert_eq!(pod_dns(&tuned, "web", false, &at).unwrap().options, vec!["ndots:1".to_string()]);
    }

    #[test]
    fn expands_variables() {
        let env = vec![("A".to_string(), "1".to_string()), ("B".to_string(), "x".to_string())];
        assert_eq!(expand("$(A)-$(B)", &env), "1-x");
        assert_eq!(expand("$(MISSING)", &env), "$(MISSING)");
        assert_eq!(expand("$$(A)", &env), "$(A)");
        assert_eq!(expand("cost $5", &env), "cost $5");
    }
}
