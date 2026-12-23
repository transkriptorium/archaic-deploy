//! Glue functions as services: `glue-reading-vote-0-2-0` for `reading_vote@0.2.0`. A function that somebody publishes on the website gets its service without an
//! administrator. So its entry is made here, from what the builder says of the function and from the image's digest, and a plan that would do anything else than add
//! that one service is refused.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    Action, Closed, Deployment, ImageRef, Plan, ServiceEntry, ServiceKind, Settings,
    deployment_name,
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

const PORTS: [&str; 3] = ["pool", "json", "image"];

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
        let hex = hex.is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        let ports = self.inputs.values().chain(self.outputs.values());
        if self.name.contains('-') || ["builder", "publisher"].contains(&self.name.as_str()) {
            return no("no function has this name");
        } else if self.version.split('.').count() != 3 || !self.version.split('.').all(number) {
            return no("its version is not MAJOR.MINOR.PATCH");
        } else if !hex {
            return no("its fingerprint is none");
        } else if ports.into_iter().any(|t| !PORTS.contains(&t.as_str())) {
            return no("it has a port of a type nobody knows");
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
    if !digest.is_some_and(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit())) {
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

/// Whether a plan adds the service of `glue_entry` and does nothing else, so that it may be applied without an administrator. `after`: every deployment there is
/// once it is applied. Everything that is not looked at here would be a way for a publication to do more than it may.
pub fn only_this(
    plan: &Plan,
    service: &ServiceKind,
    entry: &ServiceEntry,
    after: &[Deployment],
    s: &GlueSettings,
) -> Result<(), GlueError> {
    let name = deployment_name(service, None, 0).map_err(|e| GlueError(e.to_string()))?;
    let mut changes = plan.items.iter().filter(|i| i.action != Action::Keep);
    match (changes.next(), changes.next()) {
        (Some(i), None) if i.action == Action::Create && i.name == name => {}
        (None, _) => return no(format!("the plan does not add {name}")),
        _ => return no(format!("the plan does more than add {name}")),
    }
    let Some(d) = after.iter().find(|d| d.name == name) else {
        return no(format!("{name} is not in what the plan leads to"));
    };
    let same = match &d.settings {
        Settings::Service(x) => {
            let (closed, function) = (entry.closed, entry.function.is_some());
            function
                && closed.is_some()
                && x.closed == closed
                && x.gpu_memory_mib == 0
                && x.args.is_empty()
                && x.mounts.is_empty()
                && x.env == entry.env
                && x.model.is_none()
        }
        Settings::Vllm(_) => false,
    };
    if !same || d.service != *service || d.image != entry.image {
        return no(format!("{name} is not what was published"));
    }
    let on_it = after
        .iter()
        .filter(|o| o.placement.host == d.placement.host);
    let walls = on_it.filter_map(|o| match &o.settings {
        Settings::Service(x) => x.closed.filter(|c| c.is_function()).map(Closed::walls),
        Settings::Vllm(_) => None,
    });
    let memory: Vec<u64> = walls.map(|w| w.memory_mib.into()).collect();
    if memory.len() as u64 > s.max_services.into() {
        return no(format!(
            "more than {} glue services on {}",
            s.max_services, d.placement.host
        ));
    }
    if memory.iter().sum::<u64>() > s.max_memory_mib.into() {
        return no(format!(
            "glue services with more than {} MiB on {}",
            s.max_memory_mib, d.placement.host
        ));
    }
    Ok(())
}
