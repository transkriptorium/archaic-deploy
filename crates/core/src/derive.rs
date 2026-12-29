//! From recipe requirements to the wanted deployments, before any placement.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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
    #[error("service {0} says nothing of the models it takes: its catalogue entry has no `model`")]
    ServiceTakesNoModel(String),
    #[error("model {1} for service {0} is asked for as more than one set of files")]
    TwoDigests(String, ModelId),
    #[error("model {1} for service {0} has no digest: nothing says which files it is")]
    NoDigest(String, ModelId),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ModelReq {
    pub model: ModelId,
    #[serde(default)]
    pub min_context: Option<u64>,
}

/// A model that a service of its own is asked to run: exactly these files, wherever they come from. Two needs with the same service,
/// model and digest are one deployment; another version, or another digest, is another.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ServiceModelReq {
    pub service: String,
    /// Its name with its exact version, as in `name@3`: only for people and for a deployment's name.
    pub model: ModelId,
    /// `sha256:...` over its files (`digest_of`): what the node mounts.
    pub digest: String,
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
    /// By the recipe's own key. A file written before this existed has none.
    #[serde(default)]
    pub service_models: BTreeMap<String, ServiceModelReq>,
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
    /// The digest of the model's files, for a service that runs one.
    pub weights: Option<String>,
}

fn slug_of(id: &str) -> String {
    let mut slug = String::new();
    for c in id.to_lowercase().chars() {
        match c {
            'a'..='z' | '0'..='9' => slug.push(c),
            _ if !slug.ends_with('-') => slug.push('-'),
            _ => {}
        }
    }
    slug
}

/// `<service>-<slug>-<n>` for vLLM; for another service that runs a model `<service>-<name>-<version>-<n>`, where a name that is too
/// long is cut but its version never is, and six digits of a hash over service, whole name and version tell it from another;
/// `<service>-<n>` otherwise. At most 63 chars. The names of vLLM's deployments are what they always were: a changed name restarts
/// a model.
pub fn deployment_name(
    service: &ServiceKind,
    model: Option<&ModelId>,
    replica: u32,
) -> Result<DeploymentName, DeriveError> {
    let svc = service.as_str();
    let tail = format!("-{replica}");
    let name = match model {
        Some(m) if *service == ServiceKind::Vllm => {
            let mut slug = slug_of(m.as_ref());
            let room = 63 - svc.len() - 1 - tail.len();
            slug.truncate(room);
            if !slug.chars().any(|c| c.is_ascii_alphanumeric()) {
                return Err(DeriveError::BadModelId(m.clone()));
            }
            format!("{svc}-{}{tail}", slug.trim_matches('-'))
        }
        Some(m) => {
            let (name, version) = m.as_ref().rsplit_once('@').unwrap_or((m.as_ref(), ""));
            let (slug, ver) = (slug_of(name), slug_of(version));
            let (slug, ver) = (slug.trim_matches('-'), ver.trim_matches('-'));
            if !slug.chars().any(|c| c.is_ascii_alphanumeric()) {
                return Err(DeriveError::BadModelId(m.clone()));
            }
            let whole = |slug: &str, hash: &str| {
                let parts = [svc, slug, ver, hash].into_iter().filter(|p| !p.is_empty());
                format!("{}{tail}", parts.collect::<Vec<_>>().join("-"))
            };
            let plain = whole(slug, "");
            if plain.len() <= 63 {
                plain
            } else {
                let sum = Sha256::digest(format!("{svc}\0{name}\0{version}"));
                let hash: String = sum.iter().take(3).map(|b| format!("{b:02x}")).collect();
                let ver = &ver[..ver.len().min(12)];
                let room =
                    63usize.saturating_sub(svc.len() + 3 + ver.len() + hash.len() + tail.len());
                let cut = &slug[..slug.len().min(room)];
                let cut = cut.trim_end_matches('-');
                let parts = [svc, cut, ver, hash.as_str()];
                let parts = parts.into_iter().filter(|p| !p.is_empty());
                format!("{}{tail}", parts.collect::<Vec<_>>().join("-"))
            }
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
    /// The models that services of their own were asked to run: service and `name@version`. A file written before this has none.
    #[serde(default)]
    pub service_models: Vec<(String, ModelId)>,
    /// What runs of that now. It is left as it is: nobody can say what this recipe would have of it.
    #[serde(default)]
    pub left_alone: Vec<DeploymentName>,
}

impl Refused {
    /// `e` is why there is no plan at all, as no place was found. What stays because of `refused` may be what has the place.
    pub fn beside(refused: &[Refused], e: String) -> String {
        let all = refused
            .iter()
            .map(|r| format!("recipe {} is refused ({})", r.recipe, r.why));
        match refused.is_empty() {
            true => e,
            false => format!(
                "{e}. {}; what it needs, and whatever would be deleted, keeps its place until that is repaired or the recipe is left out",
                all.collect::<Vec<_>>().join(", ")
            ),
        }
    }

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
                .service_models
                .iter()
                .any(|(s, m)| s.parse().is_ok_and(|s| is(&s, Some(m))))
            || self
                .services
                .iter()
                .any(|s| s.parse().is_ok_and(|s| is(&s, None)))
    }
}

/// `derive`, where one recipe that the catalogue cannot serve does not stop the others: it is given back with the reason.
///
/// What else it needs still counts, as far as the catalogue has it: how much context, and whether it has to be up all the time. So
/// what runs for it and for others too does not become less because of a mistake elsewhere. What it alone needs is wanted only when
/// it runs already (`runs`): a refused recipe starts nothing. `Plan::refuse` then sees to it that nothing of it is changed.
///
/// An error is of the hosts file, or of recipes that do not go together.
pub fn derive_each(
    reqs: &[RecipeReqs],
    cat: &Catalogue,
    fleet: &FleetFile,
    runs: &dyn Fn(&DeploymentName) -> bool,
) -> Result<(Vec<Wanted>, Vec<Refused>), DeriveError> {
    let (mut good, mut parts, mut refused) = (Vec::new(), Vec::new(), Vec::new());
    for r in reqs {
        let Err(e) = derive(std::slice::from_ref(r), cat, fleet) else {
            good.push(r.clone());
            continue;
        };
        let one = |models: BTreeMap<_, _>,
                   services: BTreeMap<_, _>,
                   service_models: BTreeMap<_, _>| RecipeReqs {
            recipe: r.recipe.clone(),
            models,
            services,
            service_models,
        };
        let models = r.models.iter().map(|(k, m)| {
            one(
                [(k.clone(), m.clone())].into(),
                BTreeMap::new(),
                BTreeMap::new(),
            )
        });
        let services = r.services.iter().map(|(k, s)| {
            one(
                BTreeMap::new(),
                [(k.clone(), s.clone())].into(),
                BTreeMap::new(),
            )
        });
        let service_models = r.service_models.iter().map(|(k, m)| {
            one(
                BTreeMap::new(),
                BTreeMap::new(),
                [(k.clone(), m.clone())].into(),
            )
        });
        let served = |p: &RecipeReqs| derive(std::slice::from_ref(p), cat, fleet).is_ok();
        parts.extend(models.chain(services).chain(service_models).filter(served));
        refused.push(Refused {
            recipe: r.recipe.clone(),
            why: e.to_string(),
            models: r.models.values().map(|m| m.model.clone()).collect(),
            services: r.services.keys().cloned().collect(),
            service_models: r
                .service_models
                .values()
                .map(|m| (m.service.clone(), m.model.clone()))
                .collect(),
            left_alone: vec![],
        });
    }
    let of_others: BTreeSet<_> = derive(&good, cat, fleet)?
        .into_iter()
        .map(|w| w.name)
        .collect();
    // a part that does not go together with the others must not take their plan away
    for p in parts {
        good.push(p);
        if derive(&good, cat, fleet).is_err() {
            good.pop();
        }
    }
    let mut wanted = derive(&good, cat, fleet)?;
    wanted.retain(|w| of_others.contains(&w.name) || runs(&w.name));
    Ok((wanted, refused))
}

fn replica_of(s: &ServiceKind, name: &DeploymentName) -> bool {
    let rest = name.as_ref().strip_prefix(s.as_str());
    let number = rest.and_then(|r| r.strip_prefix('-'));
    number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Published functions stay until an administrator takes them away on purpose: no recipe has to need one, and a missing entry in
/// the catalogue is no such purpose but a mistake. `told` is what the machines run or were told to run; one that sleeps has no
/// container, so a control has to give what it told. Gives back those that the catalogue has, as the needs of a recipe, and those
/// whose entry is missing: nobody can say what they are, so they stay as they are (`Plan::without_entry`).
pub fn functions_told<'a>(
    told: impl IntoIterator<Item = &'a DeploymentName>,
    cat: &Catalogue,
) -> (RecipeReqs, Vec<DeploymentName>) {
    let mut stay = RecipeReqs {
        recipe: "published functions".into(),
        models: BTreeMap::new(),
        services: BTreeMap::new(),
        service_models: BTreeMap::new(),
    };
    let mut missing = BTreeSet::new();
    for name in told {
        if let Some(s) = cat.function(name) {
            let req = ServiceReq { concurrency: 1 };
            stay.services.insert(s.to_string(), req);
        } else if name.as_ref().starts_with("glue-")
            && !cat.services.keys().any(|s| replica_of(s, name))
        {
            missing.insert(name.clone());
        }
    }
    (stay, missing.into_iter().collect())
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
    // (service, model) -> (largest min_context, recipes needing it, digests asked for)
    type Need<'a> = (Option<u64>, BTreeSet<&'a str>, BTreeSet<&'a str>);
    let mut needs: BTreeMap<(ServiceKind, Option<ModelId>), Need> = BTreeMap::new();
    for r in reqs {
        for m in r.models.values() {
            let n = needs
                .entry((ServiceKind::Vllm, Some(m.model.clone())))
                .or_default();
            n.0 = n.0.max(m.min_context);
            n.1.insert(&r.recipe);
        }
        for m in r.service_models.values() {
            let service: ServiceKind = m
                .service
                .parse()
                .map_err(|_| DeriveError::UnknownService(m.service.clone()))?;
            let n = needs.entry((service, Some(m.model.clone()))).or_default();
            n.1.insert(&r.recipe);
            n.2.insert(&m.digest);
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
    for ((service, model), (min_context, recipes, digests)) in needs {
        let mut weights = None;
        let (entry, replicas, image) = match &model {
            Some(m) if service != ServiceKind::Vllm => {
                let e = cat
                    .services
                    .get(&service)
                    .ok_or_else(|| DeriveError::UnknownService(service.to_string()))?;
                if e.model.is_none() {
                    return Err(DeriveError::ServiceTakesNoModel(service.to_string()));
                }
                let mut all = digests.iter();
                match (all.next(), all.next()) {
                    (Some(d), None) => weights = Some((*d).to_owned()),
                    (None, _) => return Err(DeriveError::NoDigest(service.to_string(), m.clone())),
                    _ => return Err(DeriveError::TwoDigests(service.to_string(), m.clone())),
                }
                (WantedEntry::Service(e.clone()), e.replicas, e.image.clone())
            }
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
                weights: weights.clone(),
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
