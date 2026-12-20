//! The node's policy, enforced at the host itself, so every start (the start
//! route, an apply, a Manager restart or on-demand launch, adoption) passes it.
//!
//! This is a type rule: `run`, and every node Manager and route, take
//! `Arc<PolicyHost<H>>`, never `Arc<dyn Host>`, and the inner host is private,
//! so no node path can be built on a raw runtime. Coerce to `Arc<dyn Host>`
//! only inside, after the `PolicyHost` was taken (as `run` does).

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{
    ContainerId, ContainerRuntime, ContainerSpec, ContainerState, GpuInfo, GpuSource, HostError,
    LABEL_FLEET, ManagedContainer,
};
use async_trait::async_trait;

use crate::owned::is_owned;

/// A host that starts only what `policy` allows and carries `fleet`'s label,
/// and stops, inspects or reads logs only of `fleet`'s own containers.
pub struct PolicyHost<H> {
    inner: H,
    policy: AgentPolicy,
    fleet: String,
}

impl<H: ContainerRuntime> PolicyHost<H> {
    /// `fleet` comes from the node's `control.json`, never from the wire.
    pub fn new(inner: H, policy: AgentPolicy, fleet: String) -> Self {
        Self {
            inner,
            policy,
            fleet,
        }
    }

    /// True for this fleet's container, false for one that no longer exists
    /// (or never did); refused for anything else on the host.
    async fn owned(&self, id: &ContainerId) -> Result<bool, HostError> {
        let all = self.inner.list_managed().await?;
        match all.iter().find(|c| c.id == *id) {
            None => Ok(false),
            Some(c) if is_owned(c, &self.fleet) => Ok(true),
            Some(_) => Err(HostError::Refused(format!(
                "container {} is not this node's",
                id.0
            ))),
        }
    }
}

#[async_trait]
impl<H: ContainerRuntime> ContainerRuntime for PolicyHost<H> {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        if spec.labels.get(LABEL_FLEET) != Some(&self.fleet) {
            return Err(HostError::Refused(format!(
                "{} does not carry this node's fleet label",
                spec.name
            )));
        }
        let spec = self.policy.check(spec).map_err(HostError::Refused)?;
        // Starting replaces a container of the same name; never one that is not ours.
        let all = self.inner.list_managed().await?;
        if let Some(c) = all.iter().find(|c| c.name == spec.name)
            && !is_owned(c, &self.fleet)
        {
            return Err(HostError::Refused(format!(
                "{} is the name of a container that is not this node's",
                spec.name
            )));
        }
        // Re-check right before create: a mount path that changed since is refused.
        if self.policy.check(&spec).as_ref() != Ok(&spec) {
            return Err(HostError::Refused(format!(
                "{} changed on disk between check and start",
                spec.name
            )));
        }
        self.inner.start(&spec).await
    }
    // An id the runtime does not list may still name an unlabelled container
    // (the gateway, say), so it never reaches the runtime: gone is stopped.
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        if self.owned(id).await? {
            self.inner.stop(id).await?;
        }
        Ok(())
    }
    // shortcut: each call lists the host's containers; fine for a node's handful, cache if reconcile gets slow.
    async fn state(&self, id: &ContainerId) -> Result<ContainerState, HostError> {
        if self.owned(id).await? {
            self.inner.state(id).await
        } else {
            Ok(ContainerState::Missing)
        }
    }
    async fn logs(&self, id: &ContainerId, tail: usize) -> Result<Vec<String>, HostError> {
        if !self.owned(id).await? {
            return Err(HostError::Refused(format!("no container {}", id.0)));
        }
        self.inner.logs(id, tail).await
    }
    /// Every managed container, so the node can tell its own from foreign ones.
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        self.inner.list_managed().await
    }
    async fn pull(&self, image: &str) -> Result<(), HostError> {
        self.policy.check_image(image).map_err(HostError::Refused)?;
        self.inner.pull(image).await
    }
}

#[async_trait]
impl<H: GpuSource> GpuSource for PolicyHost<H> {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        self.inner.gpus().await
    }
}
