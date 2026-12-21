//! The ownership rule: a node touches only containers carrying its fleet
//! label. Every node path that lists, reports or stops containers goes
//! through here, so one that forgets the filter does not compile into use.

use archaic_deploy_core::{ContainerRuntime, HostError, LABEL_FLEET, ManagedContainer};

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
