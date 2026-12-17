//! From recipe requirements to the wanted deployments, before any placement.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use serde::Deserialize;

use crate::{
    Catalogue, DeploymentName, FleetFile, ImageRef, ModelId, Policy, PolicyKind, ServiceEntry,
    ServiceKind, VllmEntry,
};

#[derive(Debug, thiserror::Error)]
pub enum DeriveError {
    #[error("model {0} is not in the catalogue")]
    UnknownModel(ModelId),
    #[error("service {0:?} is not one this deployer runs")]
    UnknownService(String),
    #[error(
        "{0}: the image digest is the all-zero placeholder; set the real digest before deriving"
    )]
    PlaceholderImage(String),
    #[error("requirements json: {0}")]
    BadRequirementsJson(#[from] serde_json::Error),
    #[error("models key {0:?}: only \"vllm\" is known")]
    UnknownVllmServiceKey(String),
    #[error("deployments {0} and {1} need the same name {2}")]
    NameCollision(ModelId, ModelId, DeploymentName),
    #[error("model id {0} has no letters or digits to name a deployment from")]
    BadModelId(ModelId),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ModelReq {
    pub model: ModelId,
    #[serde(default)]
    pub min_context: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ServiceReq {
    /// A hint only: replicas come from the catalogue.
    pub concurrency: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RecipeReqs {
    pub recipe: String,
    #[serde(default)]
    pub models: BTreeMap<String, ModelReq>,
    #[serde(default)]
    pub services: BTreeMap<String, ServiceReq>,
}

impl RecipeReqs {
    pub fn from_json(json: &str) -> Result<Self, DeriveError> {
        let r: Self = serde_json::from_str(json)?;
        match r.models.keys().find(|k| *k != "vllm") {
            Some(k) => Err(DeriveError::UnknownVllmServiceKey(k.clone())),
            None => Ok(r),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WantedEntry {
    Vllm(VllmEntry),
    Service(ServiceEntry),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wanted {
    pub name: DeploymentName,
    pub service: ServiceKind,
    pub model: Option<ModelId>,
    pub replica: u32,
    pub image: ImageRef,
    pub min_context: Option<u64>,
    pub policy: Policy,
    pub entry: WantedEntry,
}

/// `<service>-<slug>-<n>` for vLLM, `<service>-<n>` otherwise; at most 63 chars.
pub fn deployment_name(
    service: ServiceKind,
    model: Option<&ModelId>,
    replica: u32,
) -> Result<DeploymentName, DeriveError> {
    let svc = key_of(service);
    let tail = format!("-{replica}");
    let name = match model {
        Some(m) if service == ServiceKind::Vllm => {
            let mut slug = String::new();
            for c in m.as_ref().to_lowercase().chars() {
                match c {
                    'a'..='z' | '0'..='9' => slug.push(c),
                    _ if !slug.ends_with('-') => slug.push('-'),
                    _ => {}
                }
            }
            let room = 63 - svc.len() - 1 - tail.len();
            slug.truncate(room);
            if !slug.chars().any(|c| c.is_ascii_alphanumeric()) {
                return Err(DeriveError::BadModelId(m.clone()));
            }
            format!("{svc}-{}{tail}", slug.trim_matches('-'))
        }
        _ => format!("{svc}{tail}"),
    };
    Ok(DeploymentName::try_new(name).expect("lowercase alphanumerics and dashes, at most 63"))
}

/// The lowercase key a recipe uses for a service; the inverse of `kind_of`.
fn key_of(service: ServiceKind) -> &'static str {
    match service {
        ServiceKind::Vllm => "vllm",
        ServiceKind::Pero => "pero",
        ServiceKind::Layout => "layout",
        ServiceKind::Tatr => "tatr",
        ServiceKind::Kraken => "kraken",
        ServiceKind::Gridsep => "gridsep",
    }
}

fn kind_of(s: &str) -> Result<ServiceKind, DeriveError> {
    match s {
        "pero" => Ok(ServiceKind::Pero),
        "layout" => Ok(ServiceKind::Layout),
        "tatr" => Ok(ServiceKind::Tatr),
        "kraken" => Ok(ServiceKind::Kraken),
        "gridsep" => Ok(ServiceKind::Gridsep),
        _ => Err(DeriveError::UnknownService(s.into())),
    }
}

pub fn derive(
    reqs: &[RecipeReqs],
    cat: &Catalogue,
    fleet: &FleetFile,
) -> Result<Vec<Wanted>, DeriveError> {
    // (service, model) -> (largest min_context, recipes needing it)
    type Need<'a> = (Option<u64>, BTreeSet<&'a str>);
    let mut needs: BTreeMap<(ServiceKind, Option<ModelId>), Need> = BTreeMap::new();
    for r in reqs {
        for m in r.models.values() {
            let n = needs
                .entry((ServiceKind::Vllm, Some(m.model.clone())))
                .or_default();
            n.0 = n.0.max(m.min_context);
            n.1.insert(&r.recipe);
        }
        for s in r.services.keys() {
            needs
                .entry((kind_of(s)?, None))
                .or_default()
                .1
                .insert(&r.recipe);
        }
    }
    let mut out: Vec<Wanted> = Vec::new();
    for ((service, model), (min_context, recipes)) in needs {
        let (entry, replicas, image) = match &model {
            Some(m) => {
                let e = cat
                    .vllm
                    .get(m)
                    .ok_or_else(|| DeriveError::UnknownModel(m.clone()))?;
                (WantedEntry::Vllm(e.clone()), e.replicas, e.image.clone())
            }
            None => {
                let e = cat
                    .services
                    .get(&service)
                    .ok_or_else(|| DeriveError::UnknownService(key_of(service).into()))?;
                (WantedEntry::Service(e.clone()), e.replicas, e.image.clone())
            }
        };
        if Catalogue::is_placeholder(&image) {
            let name = model
                .as_ref()
                .map_or_else(|| key_of(service).to_string(), |m| m.to_string());
            return Err(DeriveError::PlaceholderImage(name));
        }
        let live = recipes
            .iter()
            .any(|r| fleet.live_recipes.iter().any(|l| l == r));
        let mut policy = Policy {
            kind: if live {
                PolicyKind::AlwaysOn
            } else {
                PolicyKind::OnDemand
            },
            idle_stop_minutes: if live { None } else { NonZeroU32::new(30) },
        };
        // A model-specific override beats a service-wide one.
        let over = |specific: bool| {
            fleet.policies.iter().rev().find(|o| {
                o.service == service
                    && (o.model.is_some() == specific)
                    && (!specific || o.model == model)
            })
        };
        if let Some(o) = over(true).or_else(|| over(false)) {
            policy = o.policy.clone();
        }
        for replica in 0..replicas {
            out.push(Wanted {
                name: deployment_name(service, model.as_ref(), replica)?,
                service,
                model: model.clone(),
                replica,
                image: image.clone(),
                min_context,
                policy: policy.clone(),
                entry: entry.clone(),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    // Two model ids can slug to one name; never let one silently shadow the other.
    if let Some(w) = out.windows(2).find(|w| w[0].name == w[1].name) {
        let id = |x: &Wanted| x.model.clone().expect("only vllm names can collide");
        return Err(DeriveError::NameCollision(
            id(&w[0]),
            id(&w[1]),
            w[0].name.clone(),
        ));
    }
    Ok(out)
}
