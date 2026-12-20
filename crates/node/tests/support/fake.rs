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
    pub fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().calls.clone()
    }
    pub fn containers(&self) -> Vec<ManagedContainer> {
        self.0.lock().unwrap().containers.clone()
    }
}

#[async_trait]
impl ContainerRuntime for FakeHost {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        let mut g = self.0.lock().unwrap();
        g.calls.push(format!("start {}", spec.name));
        g.next += 1;
        let dep = &spec.labels[LABEL_DEPLOYMENT];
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
        });
        Ok(id)
    }
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        let mut g = self.0.lock().unwrap();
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
        Ok(self.0.lock().unwrap().containers.clone())
    }
    async fn pull(&self, image: &str) -> Result<(), HostError> {
        self.0.lock().unwrap().calls.push(format!("pull {image}"));
        Ok(())
    }
}

#[async_trait]
impl GpuSource for FakeHost {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        Ok(vec![])
    }
}

/// Every service is healthy while `up` is true, down otherwise.
#[derive(Clone)]
pub struct SwitchProbe(pub Arc<AtomicBool>);

impl SwitchProbe {
    pub fn up() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
}

#[async_trait]
impl Probe for SwitchProbe {
    async fn probe(&self, _: &Url, _: ServiceKind) -> Observed {
        Observed {
            health: self.0.load(Ordering::SeqCst).then_some(HealthReport {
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
