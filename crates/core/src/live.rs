use serde::{Deserialize, Serialize};

use crate::{
    ContainerId, ContainerState, DeploymentName, HostName, LABEL_FLEET, LABEL_SPEC_HASH,
    ManagedContainer, Port,
};

/// A labelled container as read from a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Live {
    pub host: HostName,
    pub id: ContainerId,
    pub deployment: DeploymentName,
    #[serde(default)]
    pub name: String,
    pub state: ContainerState,
    pub spec_hash: Option<String>,
    pub fleet: Option<String>,
    pub image: String,
    pub port: Option<u16>,
}

impl Live {
    /// Whether it has this port of the host now. One that does not run has only the wish for it.
    pub fn holds(&self, host: &HostName, port: Port) -> bool {
        self.state == ContainerState::Running
            && self.host == *host
            && self.port == Some(port.into_inner())
    }

    pub fn from_managed(host: HostName, m: &ManagedContainer) -> Live {
        Live {
            name: m.name.clone(),
            host,
            id: m.id.clone(),
            deployment: m.deployment.clone(),
            state: m.state,
            spec_hash: m.labels.get(LABEL_SPEC_HASH).cloned(),
            fleet: m.labels.get(LABEL_FLEET).cloned(),
            image: m.image.clone(),
            port: m.port,
        }
    }

    /// Ours iff the fleet label equals the fleet id.
    pub fn is_ours(&self, fleet: &str) -> bool {
        self.fleet.as_deref() == Some(fleet)
    }
}
