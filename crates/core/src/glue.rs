//! Glue functions as services: `glue-reading-vote-0-2-0` for `reading_vote@0.2.0`. A function that somebody publishes on the website gets its service without an
//! administrator. So its entry is made here, from what the builder says of the function and from the image's digest, and a plan that would do anything else than add
//! that one service is refused.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    Action, Catalogue, Closed, Deployment, ImageRef, Placement, Plan, Policy, PolicyKind,
    ServiceEntry, ServiceKind, ServiceSettings, Settings, deployment_name,
};

/// What a recipe has to know of a function. The host of recipes reads it from the catalogue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueFunction {
    pub name: String,
    pub version: String,
    /// Of its source: `sha256:<hex>`.
    pub fingerprint: String,
    /// Port to type: `pool`, `json` or `image`.
    pub inputs: BTreeMap<String, String>,
    /// Inputs a recipe may leave unwired.
    #[serde(default)]
    pub optional: BTreeSet<String>,
    pub outputs: BTreeMap<String, String>,
    /// JSON Schema of its params; null when it is not told.
    #[serde(default)]
    pub params_schema: serde_json::Value,
}

/// Set by whoever runs the control, never by a publication.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueSettings {
    /// `registry.example/archaic`: the images are `<prefix>/glue-<name>`.
    pub registry_prefix: String,
    /// Where functions may fetch images.
    #[serde(default)]
    pub images_from: Vec<Url>,
    /// The most functions on one machine that are placed without an administrator, and the memory of them all.
    #[serde(default = "sixteen")]
    pub max_services: u32,
    #[serde(default = "memory")]
    pub max_memory_mib: u32,
}

fn sixteen() -> u32 {
    16
}

fn memory() -> u32 {
    24576
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("glue: {0}")]
pub struct GlueError(String);

fn no<T>(why: impl Into<String>) -> Result<T, GlueError> {
    Err(GlueError(why.into()))
}

/// The most ports, and the largest schema of its params, in bytes.
const MOST_PORTS: usize = 32;
const SCHEMA_MAX: usize = 64 << 10;
const PORTS: [&str; 3] = ["pool", "json", "image"];

/// As a registry writes it, and a node wants it.
fn is_digest(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_port(p: &str) -> bool {
    let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
    p.len() <= 48
        && p.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && p.chars().all(ok)
}

impl GlueFunction {
    pub fn takes_an_image(&self) -> bool {
        self.inputs.values().any(|t| t == "image")
    }

    fn kebab(&self) -> String {
        self.name.replace('_', "-")
    }

    fn closed(&self) -> Closed {
        match self.takes_an_image() {
            true => Closed::ImageFunction,
            false => Closed::Function,
        }
    }

    /// `glue-reading-vote-0-2-0`, if name, version, fingerprint and ports are as the builder writes them.
    pub fn service(&self) -> Result<ServiceKind, GlueError> {
        let number = |p: &str| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p == "0" || !p.starts_with('0'))
        };
        let hex = self.fingerprint.strip_prefix("sha256:");
        let hex = hex.is_some_and(is_digest);
        let ports = self.inputs.values().chain(self.outputs.values());
        if self.name.contains('-') || ["builder", "publisher"].contains(&self.name.as_str()) {
            return no("no function has this name");
        } else if self.version.split('.').count() != 3 || !self.version.split('.').all(number) {
            return no("its version is not MAJOR.MINOR.PATCH");
        } else if !hex {
            return no("its fingerprint is none");
        } else if ports.into_iter().any(|t| !PORTS.contains(&t.as_str())) {
            return no("it has a port of a type nobody knows");
        } else if self.inputs.len() + self.outputs.len() > MOST_PORTS {
            return no("it has too many ports");
        } else if !self
            .inputs
            .keys()
            .chain(self.outputs.keys())
            .all(|p| is_port(p))
        {
            return no(
                "a port's name is a small letter or _ and then small letters, digits and _, 48 in all",
            );
        } else if self.params_schema.to_string().len() > SCHEMA_MAX {
            return no("the schema of its params is too large");
        } else if self.optional.iter().any(|o| !self.inputs.contains_key(o)) {
            return no("an input it has not may stay unwired");
        }
        let name = format!("glue-{}-{}", self.kebab(), self.version.replace('.', "-"));
        name.parse().map_err(|e| GlueError(format!("{e}")))
    }
}

/// The whole entry of a function: image and function, and nothing a publication could add to it.
pub fn glue_entry(
    f: &GlueFunction,
    image: &ImageRef,
    s: &GlueSettings,
) -> Result<(ServiceKind, ServiceEntry), GlueError> {
    let name = f.service()?;
    let own = format!(
        "{}/glue-{}@sha256:",
        s.registry_prefix.trim_end_matches('/'),
        f.kebab()
    );
    let digest = image.as_ref().strip_prefix(&own);
    if !digest.is_some_and(is_digest) {
        return no("the image is not the function's own, by its digest");
    }
    let mut env = BTreeMap::new();
    if f.takes_an_image() {
        if s.images_from.is_empty() {
            return no("it takes images, and `images_from` names no place for them");
        }
        let from: Vec<&str> = s.images_from.iter().map(Url::as_str).collect();
        env.insert("GLUE_IMAGES_FROM".into(), from.join(","));
    }
    let entry = ServiceEntry {
        image: image.clone(),
        gpu_memory_mib: 0,
        replicas: 1,
        mounts: vec![],
        env,
        args: vec![],
        closed: Some(f.closed()),
        function: Some(f.clone()),
    };
    Ok((name, entry))
}

/// An entry of a catalogue file that names a function: it is under the function's own name, closed as it must be, and brings nothing.
pub(crate) fn check_function(service: &ServiceKind, e: &ServiceEntry) -> Result<(), GlueError> {
    let Some(f) = &e.function else {
        return Ok(());
    };
    if f.service()? != *service {
        return no(format!("{}@{} is not called {service}", f.name, f.version));
    }
    if e.closed != Some(f.closed()) || e.gpu_memory_mib != 0 {
        return no(format!(
            "{service} needs `closed: {}` and no card",
            f.closed().as_str()
        ));
    }
    let repo = e.image.as_ref().split('@').next().unwrap_or_default();
    if repo.rsplit('/').next() != Some(&format!("glue-{}", f.kebab())) {
        return no(format!("{service} has the image of something else"));
    }
    crate::check_closed(e.image.as_ref(), e.closed, &e.args, &e.env, &e.mounts).map_err(GlueError)
}

/// What somebody publishes, and what is known where it is published.
pub struct Publication<'a> {
    pub function: &'a GlueFunction,
    pub image: &'a ImageRef,
    pub settings: &'a GlueSettings,
    /// With the functions that were published before.
    pub catalogue: &'a Catalogue,
}

impl Publication<'_> {
    /// Whether a plan adds the service of this function and does nothing else, so that it may be applied without an administrator.
    ///
    /// `before`: every deployment as the control told its nodes last. `after`: the very list that is sent with this plan. It is asked inside the apply, in its one
    /// slot, on the plan that was made anew there: between a look and the apply another plan could have changed something, and two people could each be the last to
    /// fit. What may come out is built here from `before`, the function and the digest, and `after` must be equal to that; so a field that nobody thought of
    /// here is refused as well.
    ///
    /// It says nothing about taking a function away. That needs a gate of its own.
    pub fn only_this(
        &self,
        plan: &Plan,
        before: &[Deployment],
        after: &[Deployment],
    ) -> Result<(), GlueError> {
        let (service, entry) = glue_entry(self.function, self.image, self.settings)?;
        if self.function.takes_an_image() {
            return no(
                "a function that takes images can reach another network, so an administrator publishes it",
            );
        }
        match self.catalogue.services.get(&service) {
            Some(e) if *e != entry => {
                return no(format!(
                    "{service} is published already, and is something else"
                ));
            }
            _ => {}
        }
        let name = deployment_name(&service, None, 0).map_err(|e| GlueError(e.to_string()))?;
        if before.iter().any(|d| d.name == name) {
            return no(format!("{name} is there already"));
        }
        // the planner says where, and nothing else of it
        let Some(placement) = after.iter().find(|d| d.name == name).map(|d| &d.placement) else {
            return no(format!("{name} is not in what the plan leads to"));
        };
        if !placement.bind.ip().is_loopback() {
            return no(format!("{name} would be open to a network"));
        }
        let new = Deployment {
            name: name.clone(),
            service,
            image: entry.image,
            settings: Settings::Service(ServiceSettings {
                gpu_memory_mib: entry.gpu_memory_mib,
                args: entry.args,
                env: entry.env,
                mounts: entry.mounts,
                model: None,
                closed: entry.closed,
            }),
            placement: placement.clone(),
            policy: resting(),
        };
        let mut allowed: Vec<&Deployment> = before.iter().chain([&new]).collect();
        let mut all: Vec<&Deployment> = after.iter().collect();
        allowed.sort_by_key(|d| &d.name);
        all.sort_by_key(|d| &d.name);
        if let Some(d) = all
            .iter()
            .zip(&allowed)
            .find(|(a, b)| a != b)
            .map(|(a, _)| a)
        {
            return no(format!("the plan leads to another {}", d.name));
        }
        if all.len() != allowed.len() {
            return no("the plan adds or leaves out another service");
        }
        self.does_only(plan, &new, before)?;
        self.fits(after, placement)
    }

    /// What the plan does is what the lists say.
    fn does_only(
        &self,
        plan: &Plan,
        new: &Deployment,
        before: &[Deployment],
    ) -> Result<(), GlueError> {
        let sleeps = |d: &Deployment| d.policy.kind == PolicyKind::OnDemand;
        let mut made = 0;
        for i in &plan.items {
            let at =
                |d: &Deployment| i.host == d.placement.host && i.to.as_ref() == Some(&d.placement);
            let fine = match before.iter().find(|d| d.name == i.name) {
                // one that sleeps has no container, and is made in every plan
                Some(d) => {
                    i.action == Action::Keep || i.action == Action::Create && sleeps(d) && at(d)
                }
                None => {
                    made += 1;
                    let nothing_there = i.from.is_none() && i.container.is_none();
                    i.name == new.name && i.action == Action::Create && at(new) && nothing_there
                }
            };
            if !fine {
                return no(format!("the plan does something else with {}", i.name));
            }
        }
        if made != 1 {
            return no(format!("the plan does not make {} once", new.name));
        }
        if plan.budgets.iter().any(|b| b.before_mib != b.after_mib) {
            return no("the plan takes memory of a card");
        }
        match plan.warnings.first() {
            Some(w) => no(format!("the plan has a warning: {w}")),
            None => Ok(()),
        }
    }

    fn fits(&self, after: &[Deployment], placement: &Placement) -> Result<(), GlueError> {
        let host = &placement.host;
        let walls = after.iter().filter(|d| d.placement.host == *host);
        let walls = walls.filter_map(|d| match &d.settings {
            Settings::Service(s) => s.closed.filter(|c| c.is_function()).map(Closed::walls),
            Settings::Vllm(_) => None,
        });
        let memory: Vec<u64> = walls.map(|w| w.memory_mib.into()).collect();
        let s = self.settings;
        if memory.len() as u64 > s.max_services.into() {
            return no(format!(
                "more than {} glue services on {host}",
                s.max_services
            ));
        }
        if memory.iter().sum::<u64>() > s.max_memory_mib.into() {
            return no(format!(
                "glue services with more than {} MiB on {host}",
                s.max_memory_mib
            ));
        }
        Ok(())
    }
}

/// A published function starts when a recipe calls it and ends when none does for a while, as `derive` has it for what no live recipe needs.
fn resting() -> Policy {
    Policy {
        kind: PolicyKind::OnDemand,
        idle_stop_minutes: std::num::NonZeroU32::new(30),
    }
}
