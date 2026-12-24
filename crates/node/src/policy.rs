//! The node's policy, enforced at the host itself, so every start (the start
//! route, an apply, a Manager restart or on-demand launch, adoption) passes it.
//!
//! This is a type rule: `run`, and every node Manager and route, take
//! `Arc<PolicyHost<H>>`, never `Arc<dyn Host>`, and the inner host is private,
//! so no node path can be built on a raw runtime. Coerce to `Arc<dyn Host>`
//! only inside, after the `PolicyHost` was taken (as `run` does).

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_agent::server::{has_scratch, unmake};
use archaic_deploy_core::{
    ContainerId, ContainerRuntime, ContainerSpec, ContainerState, GpuInfo, GpuSource, HostError,
    LABEL_DEPLOYMENT, LABEL_FLEET, ManagedContainer,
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
    /// On a thread of its own: such a folder can be large, and a disk can stand still (see `write_apart`).
    async fn clear(&self, container: &str, dep: &str) {
        let (policy, container, dep) = (self.policy.clone(), container.to_owned(), dep.to_owned());
        let clear = move || policy.clear_scratch(&container, &dep);
        let _ = tokio::task::spawn_blocking(clear).await;
    }

    /// `fleet` comes from the node's `control.json`, never from the wire.
    /// Only a policy made by `AgentPolicy::for_node` is taken.
    pub fn new(inner: H, policy: AgentPolicy, fleet: String) -> Result<Self, String> {
        if !policy.is_node() {
            return Err("a node needs a node policy (AgentPolicy::for_node)".into());
        }
        Ok(Self {
            inner,
            policy,
            fleet,
        })
    }

    /// The fleet label and the policy for every spec, all or nothing; a
    /// refusal leaves nothing made on disk. For a clean refusal of a whole
    /// desired set before anything starts (each start checks again).
    pub fn check_all(&self, specs: &[ContainerSpec]) -> Result<(), String> {
        if let Some(s) = specs
            .iter()
            .find(|s| s.labels.get(LABEL_FLEET) != Some(&self.fleet))
        {
            return Err(format!("{} does not carry this node's fleet label", s.name));
        }
        self.policy.check_all(specs).map(drop)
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

impl<H: ContainerRuntime> PolicyHost<H> {
    /// The spec `start` may create, or why not.
    async fn checked(
        &self,
        spec: &ContainerSpec,
        made: &mut Vec<std::path::PathBuf>,
    ) -> Result<ContainerSpec, HostError> {
        let spec = self
            .policy
            .check_making(spec, made)
            .map_err(HostError::Refused)?;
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
        Ok(spec)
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
        let mut made = vec![];
        let r = self.checked(spec, &mut made).await;
        if r.is_err() {
            unmake(&made);
        }
        let spec = r?;
        if has_scratch(&spec) {
            // a dead container of the same content left its folder: each begins with an empty one
            let all = self.inner.list_managed().await?;
            if let Some(c) = all.iter().find(|c| c.name == spec.name) {
                self.inner.stop(&c.id).await?;
            }
            let dep = spec.labels.get(LABEL_DEPLOYMENT).cloned();
            self.clear(&spec.name, &dep.unwrap_or_default()).await;
            self.policy
                .check_making(&spec, &mut made)
                .map_err(HostError::Refused)?;
        }
        self.inner.start(&spec).await
    }
    // An id the runtime does not list may still name an unlabelled container
    // (the gateway, say), so it never reaches the runtime: gone is stopped.
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        if self.owned(id).await? {
            let all = self.inner.list_managed().await?;
            self.inner.stop(id).await?;
            if let Some(c) = all.iter().find(|c| c.id == *id) {
                self.clear(&c.name, c.deployment.as_ref()).await;
            }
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
    async fn running(&self, fleet: &str) -> Result<Vec<ManagedContainer>, HostError> {
        self.inner.running(fleet).await
    }
    async fn takes(&self, spec: &ContainerSpec) -> Result<(), HostError> {
        self.policy.check(spec).map_err(HostError::Refused)?;
        self.inner.takes(spec).await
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
