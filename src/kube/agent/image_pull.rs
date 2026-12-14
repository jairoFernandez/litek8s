//! `imagePullPolicy` as the agent applies it: `Always` has the runtime ask
//! the registry again on every container start, so a pod that runs a moving
//! tag (`:main`, `:latest`) picks up a digest pushed since the last pull,
//! while `IfNotPresent` keeps taking what the node already has.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::podcert_e2e::{FakeRuntime, eventually};
use super::{Agent, AgentConfig};
use crate::kube::ApiState;

const IMAGE: &str = "registry.test/app:moving";

/// The root CA configmap the service account volume of every pod projects,
/// as the root CA publisher would have written it.
fn service_account(api: &ApiState) {
    let _ = api.create_object("", "configmaps", Some("default"), json!({"metadata": {"name": "kube-root-ca.crt"}, "data": {"ca.crt": ""}})).unwrap();
}

fn config(root: &std::path::Path) -> AgentConfig {
    AgentConfig {
        node_name: "n1".into(),
        root_dir: root.to_path_buf(),
        node: json!({"metadata": {"name": "n1"}}),
        node_ip: "10.0.0.5".into(),
        devices: Default::default(),
    }
}

/// `always` must not be answered from the pulled-images map: the runtime
/// does the cheap digest check, and it never ran while `Ready` short-circuited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_ready_leaves_the_cache_only_for_always() {
    let root = tempfile::tempdir().unwrap();
    let agent = Agent::new(FakeRuntime::default(), config(root.path()));
    let rt = agent.runtime().clone();
    let (tx, mut rx) = mpsc::unbounded_channel();

    assert!(!agent.image_ready(IMAGE, false, None, &tx).unwrap(), "the first use pulls");
    rx.recv().await.unwrap();
    assert!(agent.image_ready(IMAGE, false, None, &tx).unwrap(), "IfNotPresent takes the pulled image");
    assert_eq!(rt.pulls.lock().unwrap().len(), 1);

    assert!(!agent.image_ready(IMAGE, true, None, &tx).unwrap(), "Always is not ready until the registry was asked");
    rx.recv().await.unwrap();
    assert_eq!(&*rt.pulls.lock().unwrap(), &[(IMAGE.into(), false), (IMAGE.into(), true)]);
    assert!(agent.image_ready(IMAGE, false, None, &tx).unwrap());
}

/// A second pod on the same moving tag asked the registry nothing and ran
/// the digest the first one cached (#64), and the check must not repeat
/// while its own pull is in flight, or the container never starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_pod_with_always_asks_the_registry_again() {
    let api = Arc::new(ApiState::open(None, "127.0.0.1:6443".into(), false).unwrap());
    let root = tempfile::tempdir().unwrap();
    let agent = Agent::new(FakeRuntime::default(), config(root.path()));
    let rt = agent.runtime().clone();
    tokio::spawn(super::run_local(api.clone(), agent, 6443));
    eventually("the node", || api.get_object("", "nodes", "", "n1")).await;
    service_account(&api);

    let pod = |name: &str, policy: &str| {
        json!({
            "metadata": {"name": name},
            "spec": {"nodeName": "n1", "containers": [{"name": "app", "image": IMAGE, "imagePullPolicy": policy}]},
        })
    };
    let running = |name: &'static str| {
        let api = api.clone();
        async move {
            eventually(name, || {
                let pod = api.get_object("", "pods", "default", name)?;
                pod.pointer("/status/containerStatuses/0/state/running")?;
                Some(())
            })
            .await
        }
    };

    api.create_object("", "pods", Some("default"), pod("one", "Always")).unwrap();
    running("one").await;
    api.create_object("", "pods", Some("default"), pod("two", "Always")).unwrap();
    running("two").await;
    assert_eq!(&*rt.pulls.lock().unwrap(), &[(IMAGE.into(), true), (IMAGE.into(), true)]);

    api.create_object("", "pods", Some("default"), pod("three", "IfNotPresent")).unwrap();
    running("three").await;
    assert_eq!(rt.pulls.lock().unwrap().len(), 2, "IfNotPresent asks the registry nothing");
}

/// The default of a `:latest` tag is `Always` (`defaults.rs`), so the same
/// re-check applies to a pod that names no policy at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn latest_defaults_to_always_and_is_rechecked() {
    let api = Arc::new(ApiState::open(None, "127.0.0.1:6443".into(), false).unwrap());
    let root = tempfile::tempdir().unwrap();
    let agent = Agent::new(FakeRuntime::default(), config(root.path()));
    let rt = agent.runtime().clone();
    tokio::spawn(super::run_local(api.clone(), agent, 6443));
    eventually("the node", || api.get_object("", "nodes", "", "n1")).await;
    service_account(&api);

    for name in ["one", "two"] {
        api.create_object("", "pods", Some("default"), json!({
            "metadata": {"name": name},
            "spec": {"nodeName": "n1", "containers": [{"name": "app", "image": "registry.test/app:latest"}]},
        }))
        .unwrap();
        eventually(name, || {
            let pod: Value = api.get_object("", "pods", "default", name)?;
            pod.pointer("/status/containerStatuses/0/state/running")?;
            Some(())
        })
        .await;
    }
    assert_eq!(rt.pulls.lock().unwrap().iter().filter(|(_, always)| *always).count(), 2);
}
