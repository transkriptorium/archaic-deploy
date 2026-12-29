//! The model catalogue: what each vLLM model and each service needs to run, pinned by digest.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::{
    Closed, DEPLOYMENT_PLACEHOLDER, DeploymentName, GlueFunction, GpuFraction, ImageRef,
    MaxModelLen, ModelId, Mount, ServesModels, ServiceKind, check_function,
};

/// The registry host the public catalogue carries; a private overlay sets the real one.
pub const PLACEHOLDER_REGISTRY: &str = "registry.example";

#[derive(Debug, thiserror::Error)]
pub enum CatalogueError {
    #[error("catalogue yaml: {}", crate::without_value(.0))]
    Yaml(#[from] serde_yaml::Error),
    #[error("image {0} is not pinned by an @sha256:<64 hex> digest")]
    ImageNotPinned(String),
    #[error("model {0} has no fraction tiers")]
    NoTiers(ModelId),
    #[error("{0} has zero replicas")]
    ZeroReplicas(String),
    #[error("{entry}: {msg}")]
    Entry { entry: String, msg: String },
    #[error("{0} has an empty mount host_path or a zero max_num_seqs: fill in the value")]
    Unfilled(String),
    #[error("{0:?} cannot be a catalogue service")]
    BadService(ServiceKind),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FractionTier {
    pub min_card_mib: u64,
    pub fraction: GpuFraction,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VllmEntry {
    pub image: ImageRef,
    #[serde(default)]
    pub model_path: Option<String>,
    pub default_max_model_len: MaxModelLen,
    pub fractions: Vec<FractionTier>,
    #[serde(default)]
    pub max_num_seqs: Option<u32>,
    #[serde(default)]
    pub limit_mm_per_prompt: BTreeMap<String, u32>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default = "one")]
    pub replicas: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceEntry {
    pub image: ImageRef,
    pub gpu_memory_mib: u32,
    #[serde(default = "one")]
    pub replicas: u32,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// See `ServiceSettings::closed`.
    #[serde(default)]
    pub closed: Option<Closed>,
    /// Which glue function it is, for whoever checks a recipe that calls it.
    #[serde(default)]
    pub function: Option<GlueFunction>,
    /// The models it can serve and how it is told which one (what its image says of itself). Without it no model is asked of it.
    #[serde(default)]
    pub model: Option<Box<ServesModels>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalogue {
    #[serde(default)]
    pub vllm: BTreeMap<ModelId, VllmEntry>,
    #[serde(default)]
    pub services: BTreeMap<ServiceKind, ServiceEntry>,
}

fn check_image(image: &ImageRef) -> Result<(), CatalogueError> {
    let ok = image
        .as_ref()
        .rsplit_once("@sha256:")
        .is_some_and(|(_, h)| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
    if ok {
        Ok(())
    } else {
        Err(CatalogueError::ImageNotPinned(image.to_string()))
    }
}

/// A mount `host_path` may hold `{deployment}`, the placed deployment's name; any other brace is refused.
fn check_placeholders(what: impl ToString, mounts: &[Mount]) -> Result<(), CatalogueError> {
    match mounts.iter().find(|m| {
        m.host_path
            .replace(DEPLOYMENT_PLACEHOLDER, "")
            .contains(['{', '}'])
    }) {
        Some(m) => Err(CatalogueError::Entry {
            entry: what.to_string(),
            msg: format!(
                "mount host_path {}: the only placeholder is {DEPLOYMENT_PLACEHOLDER}",
                m.host_path
            ),
        }),
        None => Ok(()),
    }
}

fn check_replicas(what: impl ToString, n: u32) -> Result<(), CatalogueError> {
    if n == 0 {
        return Err(CatalogueError::ZeroReplicas(what.to_string()));
    }
    Ok(())
}

impl Catalogue {
    pub fn from_yaml(yaml: &str) -> Result<Self, CatalogueError> {
        // Via Value because it rejects duplicate keys; map targets would keep the last one.
        let value: serde_yaml::Value = serde_yaml::from_str(yaml)?;
        // Entry by entry first, so a bad value names the entry that holds it.
        for (section, map) in value.as_mapping().into_iter().flatten() {
            for (name, e) in map.as_mapping().into_iter().flatten() {
                let entry = format!(
                    "{} {}",
                    section.as_str().unwrap_or("?"),
                    name.as_str().unwrap_or("?")
                );
                let bad = |e: serde_yaml::Error| CatalogueError::Entry {
                    entry: entry.clone(),
                    msg: crate::without_value(&e),
                };
                match section.as_str() {
                    Some("vllm") => {
                        drop(serde_yaml::from_value::<VllmEntry>(e.clone()).map_err(bad)?)
                    }
                    Some("services") => {
                        drop(serde_yaml::from_value::<ServiceEntry>(e.clone()).map_err(bad)?)
                    }
                    _ => {}
                }
            }
        }
        let cat: Self = serde_yaml::from_value(value)?;
        for (model, e) in &cat.vllm {
            check_image(&e.image)?;
            if e.model_path.as_deref().is_some_and(|p| p.trim().is_empty())
                || e.max_num_seqs == Some(0)
                || e.mounts.iter().any(|m| m.host_path.trim().is_empty())
            {
                return Err(CatalogueError::Unfilled(format!("vllm {model}")));
            }
            if e.fractions.is_empty() {
                return Err(CatalogueError::NoTiers(model.clone()));
            }
            check_placeholders(format!("vllm {model}"), &e.mounts)?;
            check_replicas(model, e.replicas)?;
        }
        for (kind, e) in &cat.services {
            if *kind == ServiceKind::Vllm {
                return Err(CatalogueError::BadService(kind.clone()));
            }
            check_image(&e.image)?;
            if e.mounts.iter().any(|m| m.host_path.trim().is_empty()) {
                return Err(CatalogueError::Unfilled(format!("service {kind:?}")));
            }
            check_placeholders(format!("service {kind:?}"), &e.mounts)?;
            check_replicas(format!("{kind:?}"), e.replicas)?;
            check_function(kind, e).map_err(|err| CatalogueError::Entry {
                entry: format!("services {kind}"),
                msg: err.to_string(),
            })?;
        }
        Ok(cat)
    }

    /// The published function that a deployment of this name is.
    pub fn function(&self, name: &DeploymentName) -> Option<&ServiceKind> {
        let service = name.as_ref().strip_suffix("-0")?;
        let mut all = self.services.iter();
        let f = all.find(|(s, e)| s.as_str() == service && e.function.is_some());
        f.map(|(s, _)| s)
    }

    /// True when the image is not real yet: its digest is all zeros (not published) or it sits under the public placeholder registry
    /// (the real host comes from a private catalogue overlay).
    pub fn is_placeholder(image: &ImageRef) -> bool {
        let s = image.as_ref();
        s.strip_prefix(PLACEHOLDER_REGISTRY)
            .is_some_and(|r| r.starts_with('/'))
            || s.rsplit_once("@sha256:")
                .is_some_and(|(_, h)| h.bytes().all(|b| b == b'0'))
    }

    /// Entries of `over` replace the same-key entries of `self`.
    pub fn overlay(mut self, over: Catalogue) -> Catalogue {
        self.vllm.extend(over.vllm);
        self.services.extend(over.services);
        self
    }

    pub fn shipped() -> Catalogue {
        Self::from_yaml(include_str!("../../../catalogue/catalogue.yaml"))
            .expect("the shipped catalogue is valid")
    }

    /// The shipped catalogue with each layer merged over it (maps merge key by key, anything else is replaced), validated once on the
    /// result: a layer may hold a partial entry, and an empty value one layer leaves is fine while a later layer fills it.
    pub fn from_layers(layers: &[String]) -> Result<Self, CatalogueError> {
        fn merge(base: &mut serde_yaml::Value, over: serde_yaml::Value) {
            match (base, over) {
                (serde_yaml::Value::Mapping(b), serde_yaml::Value::Mapping(o)) => {
                    for (k, v) in o {
                        match b.get_mut(&k) {
                            Some(slot) => merge(slot, v),
                            None => drop(b.insert(k, v)),
                        }
                    }
                }
                (b, o) => *b = o,
            }
        }
        let mut doc: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../../catalogue/catalogue.yaml"))?;
        for l in layers {
            merge(&mut doc, serde_yaml::from_str(l)?);
        }
        Self::from_yaml(&serde_yaml::to_string(&doc)?)
    }
}
