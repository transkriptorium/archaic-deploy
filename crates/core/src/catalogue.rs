//! The model catalogue: what each vLLM model and each service needs to run, pinned by digest.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::{GpuFraction, ImageRef, MaxModelLen, ModelId, Mount, Policy, ServiceKind};

#[derive(Debug, thiserror::Error)]
pub enum CatalogueError {
    #[error("catalogue yaml: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("image {0} is not pinned by an @sha256:<64 hex> digest")]
    ImageNotPinned(String),
    #[error("model {0} has no fraction tiers")]
    NoTiers(ModelId),
    #[error("{0} has zero replicas")]
    ZeroReplicas(String),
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
    pub policy: Policy,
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
    pub policy: Policy,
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
        let cat: Self = serde_yaml::from_value(value)?;
        for (model, e) in &cat.vllm {
            check_image(&e.image)?;
            if e.fractions.is_empty() {
                return Err(CatalogueError::NoTiers(model.clone()));
            }
            check_replicas(model, e.replicas)?;
        }
        for (kind, e) in &cat.services {
            if *kind == ServiceKind::Vllm {
                return Err(CatalogueError::BadService(*kind));
            }
            check_image(&e.image)?;
            check_replicas(format!("{kind:?}"), e.replicas)?;
        }
        Ok(cat)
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
}
