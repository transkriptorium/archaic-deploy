#![allow(dead_code)]
//! A minimal control built on the fleet crate, and fakes for the host.

pub mod fake;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_core::types::HostName;
use archaic_deploy_core::{
    Clock, ContainerId, ContainerRuntime, ContainerSpec, ContainerState, GpuInfo, GpuSource,
    HostError, ManagedContainer,
};
use archaic_deploy_fleet::{
    Accepted, Bundle, HANDSHAKE_TIMEOUT, Identity, Limits, NodeConn, Pins, Secret, accept,
    pairing_server_config, pinned_server_config, serve_node,
};
use archaic_deploy_node::ControlPin;
use archaic_deploy_node::state::save_pin;
use async_trait::async_trait;
use tokio::net::TcpListener;

pub struct Control {
    pub id: Identity,
    pub listener: TcpListener,
    pub addr: String,
}

pub async fn control() -> Control {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    Control {
        id: Identity::generate("archaic-control"),
        listener,
        addr,
    }
}

pub fn pins(ids: &[&Identity]) -> Pins {
    let p = Pins::new();
    p.set(ids.iter().map(|i| i.fingerprint()));
    p
}

impl Control {
    pub fn bundle(&self, secret: &Secret) -> String {
        Bundle {
            control: self.addr.clone(),
            control_fp: self.id.fingerprint(),
            node: HostName::try_new("node1".to_string()).unwrap(),
            secret: secret.clone(),
            expires_at: u64::MAX,
        }
        .encode()
    }

    /// Serves one pairing connection: 200 with the fleet name for `secret`,
    /// 403 for anything else.
    pub async fn pair_once(&self, secret: Secret) {
        let (tcp, _) = self.listener.accept().await.unwrap();
        let Ok(Accepted::Pairing(conn)) = accept(
            tcp,
            pinned_server_config(&self.id, Pins::new()),
            pairing_server_config(&self.id),
            HANDSHAKE_TIMEOUT,
        )
        .await
        else {
            return;
        };
        let handler = move |axum::Json(body): axum::Json<serde_json::Value>| async move {
            let sent = body["secret"].as_str().unwrap_or_default().to_string();
            if sent == String::from(secret) && body["node"] == "node1" {
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({ "fleet": "fleet-a" })),
                )
            } else {
                (
                    axum::http::StatusCode::FORBIDDEN,
                    axum::Json(serde_json::json!({})),
                )
            }
        };
        let _ = conn.serve(handler, Duration::from_secs(5)).await;
    }

    /// Accepts one node connection from a node whose key is `node`.
    pub async fn node_conn(&self, node: &Identity, l: &Limits) -> NodeConn {
        let (tcp, _) = self.listener.accept().await.unwrap();
        let Accepted::Node(tls) = accept(
            tcp,
            pinned_server_config(&self.id, pins(&[node])),
            pairing_server_config(&self.id),
            HANDSHAKE_TIMEOUT,
        )
        .await
        .unwrap() else {
            panic!("not a node connection")
        };
        serve_node(tls, l, HANDSHAKE_TIMEOUT).await.unwrap().1
    }
}

/// A state directory as `pair` leaves it, without the network.
pub fn paired_state(dir: &Path, control: &Control) -> Identity {
    let me = Identity::generate("node1");
    std::fs::create_dir_all(dir).unwrap();
    me.save(dir, "node").unwrap();
    save_pin(
        dir,
        &ControlPin {
            control: control.addr.clone(),
            control_fp: control.id.fingerprint(),
            control_next_fp: None,
            node: HostName::try_new("node1".to_string()).unwrap(),
            fleet: "fleet-a".into(),
        },
    )
    .unwrap();
    me
}

pub fn temp_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("node-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Three containers: this fleet's, an agent-managed one (no fleet label) and
/// another fleet's. `stopped` records what the node stopped; `calls` records
/// `start <name>`, `logs <id>` and `pull <image>`. Clones share both logs.
/// `on_list` runs inside `list_managed`, which the policy calls between its
/// check and the start: a test swaps the filesystem there.
#[derive(Default, Clone)]
pub struct FakeHost {
    pub stopped: Arc<std::sync::Mutex<Vec<String>>>,
    pub calls: Arc<std::sync::Mutex<Vec<String>>>,
    #[allow(clippy::type_complexity)]
    pub on_list: Arc<std::sync::Mutex<Option<Box<dyn Fn() + Send>>>>,
}

pub fn container(id: &str, fleet: Option<&str>) -> ManagedContainer {
    ManagedContainer {
        id: ContainerId(id.into()),
        deployment: archaic_deploy_core::DeploymentName::try_new(id.to_string()).unwrap(),
        name: format!("archaic-deploy-{id}"),
        state: ContainerState::Running,
        labels: fleet
            .map(|f| (archaic_deploy_core::LABEL_FLEET.to_string(), f.to_string()))
            .into_iter()
            .collect(),
        image: String::new(),
        port: None,
        port_ip: None,
        address: None,
    }
}

#[async_trait]
impl ContainerRuntime for FakeHost {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("start {}", spec.name));
        Ok(ContainerId("new".into()))
    }
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        self.stopped.lock().unwrap().push(id.0.clone());
        Ok(())
    }
    async fn state(&self, _: &ContainerId) -> Result<ContainerState, HostError> {
        Ok(ContainerState::Running)
    }
    async fn logs(&self, id: &ContainerId, _: usize) -> Result<Vec<String>, HostError> {
        self.calls.lock().unwrap().push(format!("logs {}", id.0));
        Ok(vec![])
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        if let Some(f) = self.on_list.lock().unwrap().as_ref() {
            f();
        }
        Ok(vec![
            container("mine", Some("fleet-a")),
            container("agent", None),
            container("other", Some("fleet-b")),
        ])
    }
    async fn pull(&self, image: &str) -> Result<(), HostError> {
        self.calls.lock().unwrap().push(format!("pull {image}"));
        Ok(())
    }
}

#[async_trait]
impl GpuSource for FakeHost {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        Ok(vec![GpuInfo {
            index: 0,
            total_mib: 49152,
            free_mib: 30000,
            holders: vec![],
        }])
    }
}

pub struct FixedClock(pub u64);

impl Clock for FixedClock {
    fn now(&self) -> u64 {
        self.0
    }
}

pub fn host() -> Arc<FakeHost> {
    Arc::new(FakeHost::default())
}

/// The fake behind the node's policy, as `run` requires.
pub fn policy_host() -> Arc<archaic_deploy_node::PolicyHost<FakeHost>> {
    let policy = archaic_deploy_agent::AgentPolicy::for_node("reg.test", vec![], vec![]).unwrap();
    Arc::new(
        archaic_deploy_node::PolicyHost::new(FakeHost::default(), policy, "fleet-a".into())
            .unwrap(),
    )
}
