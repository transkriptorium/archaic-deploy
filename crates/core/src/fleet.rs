//! The hosts file: the fleet's hosts, their cards and port ranges, pins and policy overrides.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::{BindAddr, HostName, HostSpec, ModelId, Policy, Port, ServiceKind};

#[derive(Debug, thiserror::Error)]
pub enum FleetError {
    #[error("hosts yaml: {}", crate::without_value(.0))]
    Yaml(#[from] serde_yaml::Error),
    #[error("fleet name {0:?} is not a valid name")]
    BadFleetName(String),
    #[error("host {host}: {reason}")]
    BadHost { host: String, reason: String },
    #[error("pin {pin}: {reason}")]
    BadPin { pin: String, reason: String },
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuDecl {
    pub index: u32,
    pub total_mib: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortRange {
    pub from: Port,
    pub to: Port,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FleetHost {
    #[serde(flatten)]
    pub spec: HostSpec,
    pub gpus: Vec<GpuDecl>,
    pub bind: BindAddr,
    pub ports: PortRange,
    #[serde(default)]
    pub mount_roots: Vec<String>,
    /// Where the node keeps the models it takes (its `--model-root`; `GET /node/v1/weights` says it). Without it no model is placed
    /// there.
    #[serde(default)]
    pub model_root: Option<String>,
    /// Takes nothing new, GPU or CPU; what it runs now plans as Move or Delete.
    #[serde(default)]
    pub draining: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub service: ServiceKind,
    #[serde(default)]
    pub model: Option<ModelId>,
    #[serde(default)]
    pub replica: Option<u32>,
    pub host: HostName,
    #[serde(default)]
    pub gpu: Option<u32>,
    #[serde(default)]
    pub port: Option<Port>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyOverride {
    pub service: ServiceKind,
    #[serde(default)]
    pub model: Option<ModelId>,
    pub policy: Policy,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetFile {
    pub fleet: String,
    #[serde(default)]
    pub live_recipes: Vec<String>,
    pub hosts: BTreeMap<HostName, FleetHost>,
    #[serde(default)]
    pub pins: Vec<Pin>,
    #[serde(default)]
    pub policies: Vec<PolicyOverride>,
}

impl FleetFile {
    pub fn from_yaml(yaml: &str) -> Result<Self, FleetError> {
        // Via Value because it rejects duplicate keys; map targets would keep the last one.
        let value: serde_yaml::Value = serde_yaml::from_str(yaml)?;
        let file: Self = serde_yaml::from_value(value)?;
        file.validate()?;
        Ok(file)
    }

    /// The checks `from_yaml` runs, for a file built in code.
    pub fn validate(&self) -> Result<(), FleetError> {
        // Same rule as `HostName`: lowercase alphanumerics and dashes, at most 63.
        if HostName::try_new(self.fleet.clone()).is_err() {
            return Err(FleetError::BadFleetName(self.fleet.clone()));
        }
        for (name, h) in &self.hosts {
            let bad = |reason: &str| {
                Err(FleetError::BadHost {
                    host: name.to_string(),
                    reason: reason.into(),
                })
            };
            let mut seen = BTreeSet::new();
            if h.gpus.is_empty() && h.spec != HostSpec::Node {
                return bad("declares no gpus");
            }
            if !h.gpus.iter().all(|g| seen.insert(g.index)) {
                return bad("declares a gpu index twice");
            }
            if h.ports.from > h.ports.to {
                return bad("port range starts after it ends");
            }
            if matches!(h.spec, HostSpec::Agent { .. }) && h.bind.ip().is_loopback() {
                return bad("an agent host cannot bind loopback");
            }
        }
        let mut used = BTreeSet::new();
        for (i, p) in self.pins.iter().enumerate() {
            let bad = |reason: &str| {
                Err(FleetError::BadPin {
                    pin: format!("#{i} ({:?} on {})", p.service, p.host),
                    reason: reason.into(),
                })
            };
            let Some(h) = self.hosts.get(&p.host) else {
                return bad("names an unknown host");
            };
            if p.gpu.is_some_and(|g| h.gpus.iter().all(|d| d.index != g)) {
                return bad("names a gpu the host does not declare");
            }
            if let Some(port) = p.port {
                if port < h.ports.from || port > h.ports.to {
                    return bad("port is outside the host's range");
                }
                if !used.insert((&p.host, port)) {
                    return bad("shares a host and port with another pin");
                }
            }
        }
        Ok(())
    }

    pub fn hosts_map(&self) -> BTreeMap<HostName, HostSpec> {
        self.hosts
            .iter()
            .map(|(n, h)| (n.clone(), h.spec.clone()))
            .collect()
    }
}
