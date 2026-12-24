//! The ownership rule: a node touches only containers carrying its fleet
//! label. Every node path that lists, reports or stops containers goes
//! through here, so one that forgets the filter does not compile into use.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use archaic_deploy_core::{
    ContainerRuntime, Host, HostError, LABEL_FLEET, ManagedContainer, Observed, Probe, ServiceKind,
};
use async_trait::async_trait;
use url::Url;

/// The managed containers labelled with `fleet`; agent-managed ones (no fleet
/// label) and other fleets' are not returned.
pub async fn owned_containers(
    host: &dyn ContainerRuntime,
    fleet: &str,
) -> Result<Vec<ManagedContainer>, HostError> {
    let mut all = host.list_managed().await?;
    all.retain(|c| is_owned(c, fleet));
    Ok(all)
}

/// Those of them that run, for whoever has a call waiting: see `ContainerRuntime::running`.
pub async fn owned_running(
    host: &dyn ContainerRuntime,
    fleet: &str,
) -> Result<Vec<ManagedContainer>, HostError> {
    let mut all = host.running(fleet).await?;
    all.retain(|c| is_owned(c, fleet));
    Ok(all)
}

/// The one test of ownership: the container's fleet label equals `fleet`.
pub fn is_owned(c: &ManagedContainer, fleet: &str) -> bool {
    c.labels.get(LABEL_FLEET).is_some_and(|f| f == fleet)
}

/// Stops every container of `fleet`; returns how many.
pub async fn stop_owned(host: &dyn ContainerRuntime, fleet: &str) -> Result<usize, HostError> {
    let mine = owned_containers(host, fleet).await?;
    for c in &mine {
        host.stop(&c.id).await?;
    }
    Ok(mine.len())
}

/// Where this machine reaches a container: its own address on the network without a way out, else `127.0.0.1` and its port, and nowhere else.
pub(crate) fn reached_at(c: &ManagedContainer) -> Option<SocketAddr> {
    let here = Ipv4Addr::LOCALHOST.into();
    if c.port_ip != Some(here) {
        return None;
    }
    c.address.or(c.port.map(|p| SocketAddr::new(here, p)))
}

/// Asks a service at the address where it is reached. A deployment says `127.0.0.1` and its port also when nothing is published there.
pub(crate) struct AtItsAddress {
    pub inner: Arc<dyn Probe>,
    pub host: Arc<dyn Host>,
    pub fleet: String,
}

#[async_trait]
impl Probe for AtItsAddress {
    // shortcut: lists the host's containers for each question, as `PolicyHost::state` does.
    async fn probe(&self, base: &Url, kind: ServiceKind) -> Observed {
        let all = owned_running(self.host.as_ref(), &self.fleet).await;
        let of = |c: &ManagedContainer| {
            c.address
                .filter(|_| c.port.is_some() && c.port == base.port())
        };
        let own = all.iter().flatten().find_map(of);
        match own.and_then(|a| Url::parse(&format!("http://{a}")).ok()) {
            Some(at) => self.inner.probe(&at, kind).await,
            None => self.inner.probe(base, kind).await,
        }
    }
}
