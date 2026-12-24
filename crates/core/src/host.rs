use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{DeploymentName, GpuInfo, LABEL_FLEET, Observed, ServiceKind, spec::ContainerSpec};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContainerId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerState {
    Running,
    Exited { code: i64 },
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedContainer {
    pub id: ContainerId,
    pub deployment: DeploymentName,
    /// The runtime's container name; empty when the runtime does not report one.
    #[serde(default)]
    pub name: String,
    pub state: ContainerState,
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub image: String,
    /// Published host port, when the runtime reports one.
    #[serde(default)]
    pub port: Option<u16>,
    /// The host address `port` is published on, when the runtime reports it.
    #[serde(default)]
    pub port_ip: Option<std::net::IpAddr>,
    /// Where it answers when it is on a network without a way out: nothing is published there, and `port` is only the one it was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<std::net::SocketAddr>,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum HostError {
    #[error("host unreachable: {0}")]
    Unreachable(String),
    #[error("host refused: {0}")]
    Refused(String),
    #[error("{0}")]
    Other(String),
}

/// Nodes and agents say their version with it in every answer. One of 0.5.0 or before sends none.
pub const VERSION_HEADER: &str = "archaic-deploy-version";

#[async_trait]
pub trait ContainerRuntime: Send + Sync {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError>;
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError>;
    async fn state(&self, id: &ContainerId) -> Result<ContainerState, HostError>;
    async fn logs(&self, id: &ContainerId, tail: usize) -> Result<Vec<String>, HostError>;
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError>;
    /// Those of `fleet` that run. For whoever has a call waiting: never held up by a container that is just being made or removed.
    async fn running(&self, fleet: &str) -> Result<Vec<ManagedContainer>, HostError> {
        let mut all = self.list_managed().await?;
        let of = |c: &ManagedContainer| c.labels.get(LABEL_FLEET).is_some_and(|f| f == fleet);
        all.retain(|c| c.state == ContainerState::Running && of(c));
        Ok(all)
    }
    /// Fetches `image` so a later `start` finds it locally.
    async fn pull(&self, image: &str) -> Result<(), HostError>;
    /// Whether it could start `spec`: the image is there, and nothing in it is refused. Asked before anything is stopped for it.
    async fn takes(&self, _spec: &ContainerSpec) -> Result<(), HostError> {
        Ok(())
    }
}

#[async_trait]
pub trait GpuSource: Send + Sync {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError>;
}

pub trait Host: ContainerRuntime + GpuSource {}
impl<T: ContainerRuntime + GpuSource> Host for T {}

/// A runtime and a GPU source that happen to live on different objects.
pub struct CombinedHost<R, G> {
    pub runtime: R,
    pub gpus: G,
}

#[async_trait]
impl<R: ContainerRuntime, G: Send + Sync> ContainerRuntime for CombinedHost<R, G> {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        self.runtime.start(spec).await
    }
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        self.runtime.stop(id).await
    }
    async fn state(&self, id: &ContainerId) -> Result<ContainerState, HostError> {
        self.runtime.state(id).await
    }
    async fn logs(&self, id: &ContainerId, tail: usize) -> Result<Vec<String>, HostError> {
        self.runtime.logs(id, tail).await
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        self.runtime.list_managed().await
    }
    async fn running(&self, fleet: &str) -> Result<Vec<ManagedContainer>, HostError> {
        self.runtime.running(fleet).await
    }
    async fn pull(&self, image: &str) -> Result<(), HostError> {
        self.runtime.pull(image).await
    }
    async fn takes(&self, spec: &ContainerSpec) -> Result<(), HostError> {
        self.runtime.takes(spec).await
    }
}

#[async_trait]
impl<R: Send + Sync, G: GpuSource> GpuSource for CombinedHost<R, G> {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        self.gpus.gpus().await
    }
}

/// Never errors: no answer is `None` in `Observed`.
#[async_trait]
pub trait Probe: Send + Sync {
    async fn probe(&self, base: &Url, kind: ServiceKind) -> Observed;
}

pub trait Clock: Send + Sync {
    /// Unix seconds.
    fn now(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}
