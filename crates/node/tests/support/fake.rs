//! The core tests' `FakeHost`, copied: containers come and go as the node
//! starts and stops them. Differences: clones share one host, every started
//! container gets a fresh id `c-<deployment>-<n>` and carries its name, as
//! Docker's do, and `add` takes a whole `ManagedContainer`.
//!
//! The call log holds `"start <container name>"`, `"stop <id>"`, `"logs <id>"`
//! and `"pull <image>"`, in order. A stopped container is gone (`Missing`).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use archaic_deploy_core::*;
use async_trait::async_trait;
use url::Url;

#[derive(Default)]
struct Inner {
    containers: Vec<ManagedContainer>,
    calls: Vec<String>,
    next: u32,
    stall_pull: bool,
    stall_stop: bool,
    stall_start: bool,
    slow: bool,
    stall_list: bool,
    refuse_stop: bool,
    started: Vec<ContainerSpec>,
}

#[derive(Default, Clone)]
pub struct FakeHost(Arc<Mutex<Inner>>);

impl FakeHost {
    pub fn add(&self, c: ManagedContainer) {
        self.0.lock().unwrap().containers.push(c);
    }
    pub fn set_state(&self, id: &str, state: ContainerState) {
        for c in &mut self.0.lock().unwrap().containers {
            if c.id.0 == id {
                c.state = state;
            }
        }
    }
    /// Pulls never answer, as from a registry stalled mid-layer.
    pub fn stall_pull(&self, on: bool) {
        self.0.lock().unwrap().stall_pull = on;
    }
    /// Docker holds one of the containers: whoever asks for all of them waits.
    pub fn stall_list(&self, on: bool) {
        self.0.lock().unwrap().stall_list = on;
    }
    /// As Docker does when a container does not die: "tried to kill container, but did not receive an exit event". It runs on.
    pub fn refuse_stop(&self, on: bool) {
        self.0.lock().unwrap().refuse_stop = on;
    }
    pub fn add_first(&self, c: ManagedContainer) {
        self.0.lock().unwrap().containers.insert(0, c);
    }
    /// The next stop, or the next start, never ends: here the node dies in the middle of it.
    pub fn stall(&self, stop: bool, start: bool) {
        let mut g = self.0.lock().unwrap();
        (g.stall_stop, g.stall_start) = (stop, start);
    }
    /// Starts and stops wait until this is off again; `calls` says that one waits.
    pub fn slow(&self, on: bool) {
        self.0.lock().unwrap().slow = on;
    }
    async fn wait(&self) {
        if self.0.lock().unwrap().slow {
            self.0.lock().unwrap().calls.push("waits".into());
        }
        while self.0.lock().unwrap().slow {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
    pub fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().calls.clone()
    }
    /// What it was told to start.
    pub fn started(&self) -> Vec<ContainerSpec> {
        self.0.lock().unwrap().started.clone()
    }
    pub fn containers(&self) -> Vec<ManagedContainer> {
        self.0.lock().unwrap().containers.clone()
    }
}

#[async_trait]
impl ContainerRuntime for FakeHost {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        self.wait().await;
        if self.0.lock().unwrap().stall_start {
            self.0.lock().unwrap().calls.push("stalled".into());
            std::future::pending::<()>().await;
        }
        let mut g = self.0.lock().unwrap();
        let dep = &spec.labels[LABEL_DEPLOYMENT];
        // without the digits of its content: most tests are not about them
        g.calls.push(format!("start archaic-deploy-{dep}"));
        g.next += 1;
        g.started.push(spec.clone());
        let id = ContainerId(format!("c-{dep}-{}", g.next));
        g.containers.retain(|c| c.name != spec.name);
        g.containers.push(ManagedContainer {
            name: spec.name.clone(),
            id: id.clone(),
            deployment: DeploymentName::try_new(dep.as_str()).unwrap(),
            state: ContainerState::Running,
            labels: spec.labels.clone().into_iter().collect(),
            image: spec.image.clone(),
            port: spec.publish.map(|p| p.1),
            port_ip: spec.publish.map(|p| p.0),
            address: None,
        });
        Ok(id)
    }
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        self.wait().await;
        if self.0.lock().unwrap().stall_stop {
            self.0.lock().unwrap().calls.push("stalled".into());
            std::future::pending::<()>().await;
        }
        let mut g = self.0.lock().unwrap();
        if g.refuse_stop {
            g.calls.push(format!("refused {}", id.0));
            return Err(HostError::Refused("docker 500: no exit event".into()));
        }
        g.calls.push(format!("stop {}", id.0));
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
    async fn logs(&self, id: &ContainerId, _tail: usize) -> Result<Vec<String>, HostError> {
        self.0.lock().unwrap().calls.push(format!("logs {}", id.0));
        Ok(vec![])
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        while self.0.lock().unwrap().stall_list {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok(self.0.lock().unwrap().containers.clone())
    }
    async fn running(&self, _fleet: &str) -> Result<Vec<ManagedContainer>, HostError> {
        let mut all = self.0.lock().unwrap().containers.clone();
        all.retain(|c| c.state == ContainerState::Running);
        Ok(all)
    }
    async fn pull(&self, image: &str) -> Result<(), HostError> {
        let stall = {
            let mut g = self.0.lock().unwrap();
            g.calls.push(format!("pull {image}"));
            g.stall_pull
        };
        if stall {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

#[async_trait]
impl GpuSource for FakeHost {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        Ok(vec![])
    }
}

/// Every service is healthy while `up` is true, down otherwise. Each probe
/// takes `delay_ms`; `inflight` counts the probes under way.
#[derive(Clone)]
pub struct SwitchProbe {
    pub up: Arc<AtomicBool>,
    pub delay_ms: Arc<AtomicU64>,
    pub inflight: Arc<AtomicU64>,
    /// The next answers, before `up` counts.
    pub next: Arc<Mutex<std::collections::VecDeque<bool>>>,
    /// How often anything was asked.
    pub asked: Arc<AtomicU64>,
    /// What never answers, by its port.
    pub dead: Arc<Mutex<Vec<u16>>>,
}

impl SwitchProbe {
    pub fn up() -> Self {
        Self {
            up: Arc::new(AtomicBool::new(true)),
            delay_ms: Arc::default(),
            inflight: Arc::default(),
            next: Arc::default(),
            asked: Arc::default(),
            dead: Arc::default(),
        }
    }
}

#[async_trait]
impl Probe for SwitchProbe {
    async fn probe(&self, at: &Url, _: ServiceKind) -> Observed {
        self.inflight.fetch_add(1, Ordering::SeqCst);
        self.asked.fetch_add(1, Ordering::SeqCst);
        let ms = self.delay_ms.load(Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        let next = self.next.lock().unwrap().pop_front();
        let up = next.unwrap_or_else(|| self.up.load(Ordering::SeqCst));
        let up = up
            && !at
                .port()
                .is_some_and(|p| self.dead.lock().unwrap().contains(&p));
        Observed {
            health: up.then_some(HealthReport {
                ok: true,
                model: None,
            }),
            models: None,
        }
    }
}

#[derive(Clone)]
pub struct FakeClock(pub Arc<AtomicU64>);

impl FakeClock {
    pub fn new(secs: u64) -> Self {
        Self(Arc::new(AtomicU64::new(secs)))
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
