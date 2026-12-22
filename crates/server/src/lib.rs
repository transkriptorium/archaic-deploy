//! archaic-deploy's own HTTP API for operators, and the builder that wires a `Manager` from a file.
//!
//! Leases (`Manager::lease`, `resolve_leased`, `ensure_leased`) belong to in-process callers such
//! as a gateway that embeds the library: a lease cannot outlive an HTTP request. The HTTP resolve
//! therefore only touches the deployment (counts as use, so idle-stop is postponed) and hands out
//! the endpoint; a caller that must not lose the model mid-call should embed the library instead.

pub mod api;

use std::collections::BTreeMap;
use std::sync::Arc;

use archaic_deploy_agent::{
    AgentClient, HttpProbe,
    nvml::{Nvml, NvmlGpus},
};
use archaic_deploy_core::{
    CombinedHost, DeploymentsFile, Held, Host, HostName, HostSpec, Manager, ManagerError, Source,
    SystemClock, Timing,
};
use archaic_deploy_docker::DockerRuntime;

pub use api::router;

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("host {host}: environment variable {var} (its agent key) is not set or empty")]
    MissingKey { host: String, var: String },
    #[error("host {host}: {reason}")]
    Host { host: String, reason: String },
}

/// One host per declared host (a local Docker daemon plus NVML, or an agent client keyed through
/// `env`). A missing key is an error naming the variable.
pub fn build_hosts(
    specs: &BTreeMap<HostName, HostSpec>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<BTreeMap<HostName, Arc<dyn Host>>, BuildError> {
    let mut hosts: BTreeMap<HostName, Arc<dyn Host>> = BTreeMap::new();
    for (name, spec) in specs {
        let bad = |reason: String| BuildError::Host {
            host: name.to_string(),
            reason,
        };
        let host: Arc<dyn Host> = match spec {
            HostSpec::Local => Arc::new(CombinedHost {
                runtime: DockerRuntime::connect_local().map_err(|e| bad(e.to_string()))?,
                gpus: NvmlGpus(Nvml::new().map_err(|e| bad(e.to_string()))?),
            }),
            HostSpec::Node => {
                return Err(bad(
                    "node hosts are reached through the control gateway".into()
                ));
            }
            HostSpec::Agent { url, key_env } => {
                let key = env(key_env)
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty())
                    .ok_or_else(|| BuildError::MissingKey {
                        host: name.to_string(),
                        var: key_env.clone(),
                    })?;
                Arc::new(AgentClient::new(url.clone(), key))
            }
        };
        hosts.insert(name.clone(), host);
    }
    Ok(hosts)
}

/// One host per declared host (a local Docker daemon plus NVML, or an agent client keyed through
/// `env`), then `apply` (or `adopt` when `launch` is false: nothing is started). A missing key is an error naming the variable. An `apply` that reports
/// problems (a dead host, an invalid declaration) is not fatal: the manager is returned with the
/// error beside it, and the affected deployments show their reason in `last_failure`.
pub async fn build_manager(
    file: &DeploymentsFile,
    env: &dyn Fn(&str) -> Option<String>,
    launch: bool,
) -> Result<(Arc<Manager>, Option<ManagerError>), BuildError> {
    build_manager_with(file, env, launch, None).await
}

/// What a process that stays gives its manager.
pub struct Resident {
    /// `Manager::set_owner`.
    pub owner: &'static str,
    /// `Manager::set_source`.
    pub source: Arc<Source>,
    /// `Manager::set_held`.
    pub held: Held,
}

/// `build_manager` for a process that stays.
pub async fn build_manager_with(
    file: &DeploymentsFile,
    env: &dyn Fn(&str) -> Option<String>,
    launch: bool,
    resident: Option<Resident>,
) -> Result<(Arc<Manager>, Option<ManagerError>), BuildError> {
    let hosts = build_hosts(&file.hosts, env)?;
    let mut manager = Manager::new(
        hosts,
        file.hosts.clone(),
        Arc::new(HttpProbe::new()),
        Arc::new(SystemClock),
        Timing::default(),
    );
    if let Some(r) = resident {
        manager.set_owner(r.owner);
        manager.set_source(r.source);
        manager.set_held(r.held);
    }
    let manager = Arc::new(manager);
    manager.set_launch(launch);
    manager.set_fleet(file.fleet.clone());
    let applied = if launch {
        manager.apply(file).await
    } else {
        manager.adopt(file).await
    }
    .err();
    Ok((manager, applied))
}
