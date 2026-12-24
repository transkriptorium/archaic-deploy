use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::types::*;
use crate::{check_closed, near};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid yaml: {}", crate::without_value(.0))]
    Yaml(#[from] serde_yaml::Error),
    #[error("bind address {0} is not loopback or private")]
    BindNotPrivate(IpAddr),
    #[error("idle_stop_minutes is only valid with on_demand")]
    IdleStopNeedsOnDemand,
    #[error("deployment {deployment} names unknown host {host}")]
    UnknownHost { deployment: String, host: String },
    #[error("deployment {deployment} is {service:?} but its settings are for the other kind")]
    SettingsMismatch {
        deployment: String,
        service: ServiceKind,
    },
    #[error("deployment {deployment} is on agent host {host} and needs a non-loopback bind")]
    LoopbackOnAgent { deployment: String, host: String },
    #[error("deployment {deployment}: {reason}")]
    Closed { deployment: String, reason: String },
    #[error("host {host}: {reason}")]
    BadHost { host: String, reason: &'static str },
    #[error("deployments {first} and {second} share the name")]
    DuplicateName { first: String, second: String },
    #[error("deployments {first} and {second} both use port {port} on host {host}")]
    PortTaken {
        first: String,
        second: String,
        host: String,
        port: u16,
    },
    #[error("deployments {first} and {second} request {total} of host {host} gpu {gpu} (over 1.0)")]
    GpuOversubscribed {
        first: String,
        second: String,
        host: String,
        gpu: u32,
        total: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentsFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet: Option<String>,
    pub hosts: BTreeMap<HostName, HostSpec>,
    pub deployments: Vec<Deployment>,
}

impl DeploymentsFile {
    /// Services whose name is close to one that this program knows by itself: any name is one now, and a slip of the pen too.
    pub fn slips(&self) -> Vec<String> {
        let near = |d: &Deployment| match &d.service {
            ServiceKind::Named(n) => near(n.as_ref()).map(|k| {
                format!(
                    "{}: service {n} is taken as one of that name; was {k} meant?",
                    d.name
                )
            }),
            _ => None,
        };
        self.deployments.iter().filter_map(near).collect()
    }

    pub fn from_yaml(yaml: &str) -> Result<Self, ConfigError> {
        // Via Value because it rejects duplicate keys; map targets would keep the last one.
        let value: serde_yaml::Value = serde_yaml::from_str(yaml)?;
        let file: Self = serde_yaml::from_value(value)?;
        for (name, spec) in &file.hosts {
            spec.validate(name)?;
        }
        for (i, d) in file.deployments.iter().enumerate() {
            validate_deployment(&file.hosts, &file.deployments[..i], d)?;
        }
        Ok(file)
    }
}

impl HostSpec {
    fn validate(&self, name: &HostName) -> Result<(), ConfigError> {
        let bad = |reason| {
            Err(ConfigError::BadHost {
                host: name.to_string(),
                reason,
            })
        };
        match self {
            HostSpec::Agent { key_env, .. } if !key_env.starts_with("ARCHAIC_DEPLOY_KEY_") => {
                bad("key_env must start with ARCHAIC_DEPLOY_KEY_")
            }
            HostSpec::Agent { url, .. } if !matches!(url.scheme(), "http" | "https") => {
                bad("url scheme must be http or https")
            }
            _ => Ok(()),
        }
    }
}

/// THE guard for adding a deployment, at file load and at runtime deploy alike: the host exists,
/// the settings match the service kind, an agent host has a non-loopback bind, and no collision
/// with `existing` (see `check_collisions`).
pub fn validate_deployment(
    hosts: &BTreeMap<HostName, HostSpec>,
    existing: &[Deployment],
    new: &Deployment,
) -> Result<(), ConfigError> {
    let deployment = new.name.to_string();
    let host = new.placement.host.to_string();
    let spec = hosts
        .get(&new.placement.host)
        .ok_or_else(|| ConfigError::UnknownHost {
            deployment: deployment.clone(),
            host: host.clone(),
        })?;
    if matches!(new.settings, Settings::Vllm(_)) != (new.service == ServiceKind::Vllm) {
        return Err(ConfigError::SettingsMismatch {
            deployment,
            service: new.service.clone(),
        });
    }
    // The manager reaches a remote deployment at its bind address.
    if matches!(spec, HostSpec::Agent { .. }) && new.placement.bind.ip().is_loopback() {
        return Err(ConfigError::LoopbackOnAgent { deployment, host });
    }
    if let Settings::Service(s) = &new.settings {
        let bad = |reason| ConfigError::Closed {
            deployment: deployment.clone(),
            reason,
        };
        let glue = [new.service.as_str(), new.name.as_ref()];
        if s.closed.is_none() && glue.iter().any(|n| n.starts_with("glue-")) {
            return Err(bad("a service called `glue-...` runs only `closed`".into()));
        }
        check_closed(new.image.as_ref(), s.closed, &s.args, &s.env, &s.mounts).map_err(bad)?;
        if s.closed.is_some() && s.gpu_memory_mib != 0 {
            return Err(bad("a closed service gets no card".into()));
        }
        if s.closed.is_some() && matches!(spec, HostSpec::Agent { .. }) {
            return Err(bad("a closed service runs only on a node".into()));
        }
    }
    check_collisions(existing, new)
}

/// Called by `validate_deployment`; name, host+port, and per host+GPU vLLM fraction sum.
pub fn check_collisions(existing: &[Deployment], new: &Deployment) -> Result<(), ConfigError> {
    let n = &new.placement;
    for e in existing {
        let p = &e.placement;
        let (first, second) = (e.name.to_string(), new.name.to_string());
        if e.name == new.name {
            return Err(ConfigError::DuplicateName { first, second });
        }
        if p.host == n.host && p.port == n.port {
            return Err(ConfigError::PortTaken {
                first,
                second,
                host: n.host.to_string(),
                port: n.port.into_inner(),
            });
        }
    }
    let Settings::Vllm(v) = &new.settings else {
        return Ok(());
    };
    let mut total = f64::from(v.gpu_memory_utilization.into_inner());
    for e in existing {
        if let Settings::Vllm(ev) = &e.settings
            && e.placement.host == n.host
            && e.placement.gpu == n.gpu
        {
            total += f64::from(ev.gpu_memory_utilization.into_inner());
            // Tolerance for f32 values that sum to exactly 1.0 in decimal.
            if total > 1.0 + 1e-6 {
                return Err(ConfigError::GpuOversubscribed {
                    first: e.name.to_string(),
                    second: new.name.to_string(),
                    host: n.host.to_string(),
                    gpu: n.gpu,
                    total,
                });
            }
        }
    }
    Ok(())
}
