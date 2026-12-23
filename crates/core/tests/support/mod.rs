//! Shared fakes for the manager, server and CLI tests. Keep this API stable.
//!
//! - `FakeHost`: `new()`, `set_gpus`, `add_container(id, deployment, state)`,
//!   `set_container_state(id, state)`, `set_container_label(id, key, value)`, `set_logs(lines)`, `calls()`. The call log holds
//!   `"start <container name>"`, `"stop <id>"`, `"logs <id>"` and `"pull <image>"`, in order. A started container is
//!   `c-<deployment>`; a stopped one is gone (`Missing`).
//! - `FakeHost::set_down(bool)` makes gpus, list_managed and start fail; `set_stop_fails(bool)` makes stop fail.
//! - `FakeProbe`: `set(base_url, Observed)`; unset URLs answer `Observed::default()`.
//! - `FakeClock`: `new(secs)`, `set`, `advance`.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use archaic_deploy_core::*;
use async_trait::async_trait;
use url::Url;

#[derive(Default)]
struct HostInner {
    gpus: Vec<GpuInfo>,
    containers: Vec<ManagedContainer>,
    logs: Vec<String>,
    calls: Vec<String>,
    started: Vec<ContainerSpec>,
    down: bool,
    stop_fails: bool,
    start_gate: Option<std::sync::Arc<tokio::sync::Notify>>,
    stop_gate: Option<std::sync::Arc<tokio::sync::Notify>>,
}

#[derive(Default)]
pub struct FakeHost(Mutex<HostInner>);

impl FakeHost {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_gpus(&self, gpus: Vec<GpuInfo>) {
        self.0.lock().unwrap().gpus = gpus;
    }
    pub fn add_container(&self, id: &str, deployment: &str, state: ContainerState) {
        self.0.lock().unwrap().containers.push(ManagedContainer {
            name: String::new(),
            id: ContainerId(id.into()),
            deployment: DeploymentName::try_new(deployment).unwrap(),
            state,
            labels: Default::default(),
            image: String::new(),
            port: None,
            port_ip: None,
            address: None,
        });
    }
    /// What `archaic-deploy` leaves for `d` when someone else runs it: a new container in the place of any other.
    pub fn run_outside(&self, id: &str, d: &Deployment) {
        let spec = container_spec(d, None).unwrap();
        let mut g = self.0.lock().unwrap();
        g.containers.retain(|c| c.deployment != d.name);
        g.containers.push(ManagedContainer {
            name: spec.name,
            id: ContainerId(id.into()),
            deployment: d.name.clone(),
            state: ContainerState::Running,
            labels: spec.labels,
            image: spec.image,
            port: None,
            port_ip: None,
            address: None,
        });
    }
    /// Someone else removes the container of `deployment`.
    pub fn remove_outside(&self, deployment: &str) {
        let name = DeploymentName::try_new(deployment).unwrap();
        self.0
            .lock()
            .unwrap()
            .containers
            .retain(|c| c.deployment != name);
    }
    /// The running containers of `deployment`.
    pub fn running(&self, deployment: &str) -> Vec<String> {
        let name = DeploymentName::try_new(deployment).unwrap();
        let g = self.0.lock().unwrap();
        let of = |c: &&ManagedContainer| c.deployment == name && c.state == ContainerState::Running;
        g.containers
            .iter()
            .filter(of)
            .map(|c| c.id.0.clone())
            .collect()
    }
    pub fn set_container_state(&self, id: &str, state: ContainerState) {
        for c in &mut self.0.lock().unwrap().containers {
            if c.id.0 == id {
                c.state = state;
            }
        }
    }
    pub fn set_container_label(&self, id: &str, key: &str, value: &str) {
        for c in &mut self.0.lock().unwrap().containers {
            if c.id.0 == id {
                c.labels.insert(key.into(), value.into());
            }
        }
    }
    pub fn set_logs(&self, lines: &[&str]) {
        self.0.lock().unwrap().logs = lines.iter().map(|l| l.to_string()).collect();
    }
    /// An unreachable host: gpus, list_managed and start fail.
    pub fn set_down(&self, down: bool) {
        self.0.lock().unwrap().down = down;
    }
    /// `start` records the container, then waits for `notify_one` on the gate; `None` removes it.
    pub fn set_start_gate(&self, gate: Option<std::sync::Arc<tokio::sync::Notify>>) {
        self.0.lock().unwrap().start_gate = gate;
    }
    /// `stop` leaves the container exited, waits for `notify_one`, then removes it (or fails).
    pub fn set_stop_gate(&self, gate: std::sync::Arc<tokio::sync::Notify>) {
        self.0.lock().unwrap().stop_gate = Some(gate);
    }
    pub fn set_stop_fails(&self, fails: bool) {
        self.0.lock().unwrap().stop_fails = fails;
    }
    pub fn started(&self) -> Vec<ContainerSpec> {
        self.0.lock().unwrap().started.clone()
    }
    pub fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().calls.clone()
    }
}

#[async_trait]
impl ContainerRuntime for FakeHost {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        let (id, gate) = {
            let mut g = self.0.lock().unwrap();
            if g.down {
                return Err(HostError::Unreachable("down".into()));
            }
            let dep = &spec.labels[LABEL_DEPLOYMENT];
            // without the digits of its content: most tests are not about them
            g.calls.push(format!("start archaic-deploy-{dep}"));
            g.started.push(spec.clone());
            // as Docker: the container of that name is replaced, and one with another name stays
            g.containers
                .retain(|c| c.deployment.as_ref() as &str != dep.as_str() || c.name != spec.name);
            let mut id = ContainerId(format!("c-{dep}"));
            if g.containers.iter().any(|c| c.id == id) {
                id.0 += "-new";
            }
            g.containers.push(ManagedContainer {
                name: spec.name.clone(),
                id: id.clone(),
                deployment: DeploymentName::try_new(dep.as_str()).unwrap(),
                state: ContainerState::Running,
                labels: spec.labels.clone().into_iter().collect(),
                image: spec.image.clone(),
                port: None,
                port_ip: None,
                address: None,
            });
            (id.clone(), g.start_gate.clone())
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        Ok(id)
    }
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        let gate = {
            let mut g = self.0.lock().unwrap();
            g.calls.push(format!("stop {}", id.0));
            g.stop_gate.clone()
        };
        if let Some(gate) = gate {
            self.set_container_state(&id.0, ContainerState::Exited { code: 0 });
            gate.notified().await;
        }
        let mut g = self.0.lock().unwrap();
        if g.stop_fails {
            return Err(HostError::Other("stop refused".into()));
        }
        g.containers.retain(|c| c.id != *id);
        Ok(())
    }
    async fn state(&self, id: &ContainerId) -> Result<ContainerState, HostError> {
        let g = self.0.lock().unwrap();
        Ok(g.containers
            .iter()
            .find(|c| c.id == *id)
            .map_or(ContainerState::Missing, |c| c.state))
    }
    async fn logs(&self, id: &ContainerId, tail: usize) -> Result<Vec<String>, HostError> {
        let mut g = self.0.lock().unwrap();
        g.calls.push(format!("logs {}", id.0));
        let skip = g.logs.len().saturating_sub(tail);
        Ok(g.logs[skip..].to_vec())
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        let g = self.0.lock().unwrap();
        if g.down {
            return Err(HostError::Unreachable("down".into()));
        }
        Ok(g.containers.clone())
    }
    async fn pull(&self, image: &str) -> Result<(), HostError> {
        self.0.lock().unwrap().calls.push(format!("pull {image}"));
        Ok(())
    }
}

#[async_trait]
impl GpuSource for FakeHost {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        // Yield so concurrent callers interleave, as they do with a real host.
        tokio::task::yield_now().await;
        let g = self.0.lock().unwrap();
        if g.down {
            return Err(HostError::Unreachable("down".into()));
        }
        Ok(g.gpus.clone())
    }
}

#[derive(Default)]
pub struct FakeProbe(Mutex<HashMap<String, Observed>>);

impl FakeProbe {
    pub fn new() -> Self {
        Self::default()
    }
    /// `base` as the manager builds it, for example `http://127.0.0.1:8300`.
    pub fn set(&self, base: &str, seen: Observed) {
        let key = Url::parse(base).unwrap().to_string();
        self.0.lock().unwrap().insert(key, seen);
    }
}

#[async_trait]
impl Probe for FakeProbe {
    async fn probe(&self, base: &Url, _kind: ServiceKind) -> Observed {
        self.0
            .lock()
            .unwrap()
            .get(base.as_str())
            .cloned()
            .unwrap_or_default()
    }
}

pub struct FakeClock(AtomicU64);

impl FakeClock {
    pub fn new(secs: u64) -> Self {
        Self(AtomicU64::new(secs))
    }
    pub fn set(&self, secs: u64) {
        self.0.store(secs, Ordering::SeqCst);
    }
    pub fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}
