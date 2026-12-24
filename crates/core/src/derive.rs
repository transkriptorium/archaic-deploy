//! From recipe requirements to the wanted deployments, before any placement.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use crate::{
    Catalogue, DeploymentName, FleetFile, ImageRef, ModelId, Policy, PolicyKind, ServiceEntry,
    ServiceKind, VllmEntry, near,
};

fn meant(name: &str) -> String {
    near(name).map_or(String::new(), |n| format!("; did you mean {n}?"))
}

#[derive(Debug, thiserror::Error)]
pub enum DeriveError {
    #[error("model {0} is not in the catalogue")]
    UnknownModel(ModelId),
    #[error("service {0:?} is not one this deployer runs{hint}", hint = meant(.0))]
    UnknownService(String),
    #[error("{0} is too long for a deployment's name: 63 characters at most")]
    NameTooLong(String),
    #[error(
        "{0}: the image is a placeholder (all-zero digest or registry.example); set the real image in a catalogue overlay before deriving"
    )]
    PlaceholderImage(String),
    #[error("requirements json: {0}")]
    BadRequirementsJson(#[from] serde_json::Error),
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
        // every `models:` key is a vLLM model (`vllm` and any other a recipe node names), each derived on its own
        Ok(serde_json::from_str(json)?)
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
    service: &ServiceKind,
    model: Option<&ModelId>,
    replica: u32,
) -> Result<DeploymentName, DeriveError> {
    let svc = service.as_str();
    let tail = format!("-{replica}");
    let name = match model {
        Some(m) if *service == ServiceKind::Vllm => {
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
    DeploymentName::try_new(name.as_str()).map_err(|_| DeriveError::NameTooLong(name))
}

/// A recipe that this catalogue cannot serve, and what it needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    pub recipe: String,
    pub why: String,
    pub models: Vec<ModelId>,
    pub services: Vec<String>,
    /// What runs of that now. It is left as it is: nobody can say what this recipe would have of it.
    #[serde(default)]
    pub left_alone: Vec<DeploymentName>,
}

impl Refused {
    /// Whether `name` is a deployment of something that the recipe needs.
    pub fn needs(&self, name: &DeploymentName) -> bool {
        let n: &str = name.as_ref();
        let Some(n) = n.rsplit_once('-').and_then(|(_, n)| n.parse().ok()) else {
            return false;
        };
        let is = |s: &ServiceKind, m: Option<&ModelId>| {
            deployment_name(s, m, n).is_ok_and(|of| of == *name)
        };
        self.models.iter().any(|m| is(&ServiceKind::Vllm, Some(m)))
            || self
                .services
                .iter()
                .any(|s| s.parse().is_ok_and(|s| is(&s, None)))
    }
}

/// `derive`, where one recipe that the catalogue cannot serve does not stop the others: it is given back with the reason. What it
/// needs may be running, so whoever makes a plan of this must not take it for unneeded: `Plan::refuse`. An error is of the hosts
/// file, or of recipes that do not go together.
pub fn derive_each(
    reqs: &[RecipeReqs],
    cat: &Catalogue,
    fleet: &FleetFile,
) -> Result<(Vec<Wanted>, Vec<Refused>), DeriveError> {
    derive(&[], cat, fleet)?;
    let (mut good, mut refused) = (Vec::new(), Vec::new());
    for r in reqs {
        match derive(std::slice::from_ref(r), cat, fleet) {
            Ok(_) => good.push(r.clone()),
            Err(e) => refused.push(Refused {
                recipe: r.recipe.clone(),
                why: e.to_string(),
                models: r.models.values().map(|m| m.model.clone()).collect(),
                services: r.services.keys().cloned().collect(),
                left_alone: vec![],
            }),
        }
    }
    Ok((derive(&good, cat, fleet)?, refused))
}

/// Published functions stay until an administrator takes them away: no recipe has to need one. `told` is what the machines run or
/// were told to run. Gives them back as the needs of a recipe, and those that the catalogue no longer has.
pub fn functions_told<'a>(
    told: impl IntoIterator<Item = &'a DeploymentName>,
    cat: &Catalogue,
) -> (RecipeReqs, Vec<DeploymentName>) {
    let mut stay = RecipeReqs {
        recipe: "published functions".into(),
        models: BTreeMap::new(),
        services: BTreeMap::new(),
    };
    let mut forgotten = BTreeSet::new();
    for name in told {
        let n: &str = name.as_ref();
        if let Some(s) = cat.function(name) {
            let req = ServiceReq { concurrency: 1 };
            stay.services.insert(s.to_string(), req);
        } else if n.starts_with("glue-") && !cat.services.keys().any(|s| n == format!("{s}-0")) {
            forgotten.insert(name.clone());
        }
    }
    (stay, forgotten.into_iter().collect())
}

pub fn derive(
    reqs: &[RecipeReqs],
    cat: &Catalogue,
    fleet: &FleetFile,
) -> Result<Vec<Wanted>, DeriveError> {
    // a slip in a name of the hosts file would otherwise only show in where things run
    let named = fleet.pins.iter().map(|p| &p.service);
    for s in named.chain(fleet.policies.iter().map(|p| &p.service)) {
        if matches!(s, ServiceKind::Named(_)) && !cat.services.contains_key(s) {
            return Err(DeriveError::UnknownService(s.to_string()));
        }
    }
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
                .entry((
                    s.parse()
                        .map_err(|_| DeriveError::UnknownService(s.clone()))?,
                    None,
                ))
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
                    .ok_or_else(|| DeriveError::UnknownService(service.to_string()))?;
                (WantedEntry::Service(e.clone()), e.replicas, e.image.clone())
            }
        };
        if Catalogue::is_placeholder(&image) {
            let name = model
                .as_ref()
                .map_or_else(|| service.to_string(), |m| m.to_string());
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
                name: deployment_name(&service, model.as_ref(), replica)?,
                service: service.clone(),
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
