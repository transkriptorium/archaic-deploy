use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::types::*;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid yaml: {0}")]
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
    pub hosts: BTreeMap<HostName, HostSpec>,
    pub deployments: Vec<Deployment>,
}

impl DeploymentsFile {
    pub fn from_yaml(yaml: &str) -> Result<Self, ConfigError> {
        let file: Self = serde_yaml::from_str(yaml)?;
        for (i, d) in file.deployments.iter().enumerate() {
            let host = d.placement.host.to_string();
            let spec =
                file.hosts
                    .get(&d.placement.host)
                    .ok_or_else(|| ConfigError::UnknownHost {
                        deployment: d.name.to_string(),
                        host: host.clone(),
                    })?;
            if matches!(d.settings, Settings::Vllm(_)) != (d.service == ServiceKind::Vllm) {
                return Err(ConfigError::SettingsMismatch {
                    deployment: d.name.to_string(),
                    service: d.service,
                });
            }
            // The manager reaches a remote deployment at its bind address.
            if matches!(spec, HostSpec::Agent { .. }) && d.placement.bind.ip().is_loopback() {
                return Err(ConfigError::LoopbackOnAgent {
                    deployment: d.name.to_string(),
                    host,
                });
            }
            check_collisions(&file.deployments[..i], d)?;
        }
        Ok(file)
    }
}

/// Shared by `from_yaml` and the runtime deploy path: name, host+port, and per host+GPU vLLM fraction sum.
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
