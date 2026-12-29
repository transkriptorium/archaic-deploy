//! Glue functions as services: `glue-reading-vote-0-2-0` for `reading_vote@0.2.0`. A function that somebody publishes on the website gets its service without an
//! administrator. So its entry is made here, from what the builder says of the function and from the image's digest, and its place too, and a
//! publication gets nothing else.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    Action, Catalogue, Closed, Deployment, FleetFile, FleetHost, HostName, HostSpec, ImageRef,
    Live, Placement, PlanItem, Policy, PolicyKind, Port, ServiceEntry, ServiceKind,
    ServiceSettings, Settings, Wanted, WantedEntry, deployment_name, validate_deployment,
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
    /// The machines functions are placed on without an administrator, in this order. None unless they are named.
    #[serde(default)]
    pub machines: Vec<HostName>,
    /// The most of them on one machine, and the memory they may use together.
    #[serde(default = "sixteen")]
    pub max_services: u32,
    #[serde(default = "memory")]
    pub max_memory_mib: u32,
}

fn sixteen() -> u32 {
    16
}

/// Sixteen functions without images.
fn memory() -> u32 {
    36864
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
    let entry = ServiceEntry {
        model: None,
        image: image.clone(),
        gpu_memory_mib: 0,
        replicas: 1,
        mounts: vec![],
        env: BTreeMap::new(),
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

/// What the control told each machine last, all of them: also a machine that has nothing to run is in it. So a record that could not be read, or only in part,
/// can't be taken for one that is empty.
#[derive(Debug, Clone, PartialEq)]
pub struct Told {
    /// The machines it was read for.
    hosts: BTreeSet<HostName>,
    all: Vec<Deployment>,
}

impl Told {
    /// `last` gives a machine's whole set as it was told last, and `None` when the control has no record of it.
    pub fn read(
        fleet: &FleetFile,
        mut last: impl FnMut(&HostName) -> Option<Vec<Deployment>>,
    ) -> Result<Self, GlueError> {
        if fleet.hosts.is_empty() {
            return no("the fleet has no machine");
        }
        let (mut all, mut names) = (vec![], BTreeSet::new());
        for host in fleet.hosts.keys() {
            let Some(set) = last(host) else {
                return no(format!("there is no record of what {host} was told"));
            };
            if let Some(d) = set.iter().find(|d| d.placement.host != *host) {
                let at = &d.placement.host;
                return no(format!(
                    "the record of {host} has {}, which is on {at}",
                    d.name
                ));
            }
            if let Some(d) = set.iter().find(|d| !names.insert(d.name.clone())) {
                return no(format!("the record has {} twice", d.name));
            }
            all.extend(set);
        }
        let hosts = fleet.hosts.keys().cloned().collect();
        Ok(Self { hosts, all })
    }
}

/// What somebody publishes, and what is known where it is published.
pub struct Publication<'a> {
    pub function: &'a GlueFunction,
    pub image: &'a ImageRef,
    pub settings: &'a GlueSettings,
    /// With every function that was ever published, also those that run nowhere any more. By this and by the registry a version stays what it is: an entry
    /// that is taken out of the catalogue lets somebody publish something else under its name.
    pub catalogue: &'a Catalogue,
    pub fleet: &'a FleetFile,
    /// The machines that answered just now with `VERSION_HEADER`. One that is silent gets no function, and neither does one of 0.5.0 or before, which has no
    /// closed services.
    pub answering: &'a BTreeSet<HostName>,
}

/// The one deployment a publication adds, and the step that starts it. Only `Publication::place` makes one, and nobody can change it.
#[derive(Debug, Clone, PartialEq)]
pub struct Addition {
    deployment: Deployment,
    item: PlanItem,
    closed: Closed,
    limits: GlueSettings,
}

impl Addition {
    pub fn deployment(&self) -> &Deployment {
        &self.deployment
    }

    pub fn item(&self) -> &PlanItem {
        &self.item
    }

    /// The one machine that is told something now, and its whole set: what it was told last and this one. The record is read here again and the machine's
    /// functions are counted again. So when it has changed since `place`, and the name, the port or the room is gone, it is an error and nothing is sent.
    pub fn join(
        self,
        told: &Told,
        fleet: &FleetFile,
    ) -> Result<(HostName, Vec<Deployment>), GlueError> {
        let host = self.deployment.placement.host.clone();
        let changed = |e: String| GlueError(format!("the machines have changed meanwhile: {e}"));
        let h = takes(&host, self.closed, &self.limits, fleet, told).map_err(changed)?;
        let port = self.deployment.placement.port;
        if !(h.ports.from..=h.ports.to).contains(&port) {
            return Err(changed(format!("{port} is none of the ports of {host}")));
        }
        validate_deployment(&fleet.hosts_map(), &told.all, &self.deployment)
            .map_err(|e| changed(e.to_string()))?;
        let own = told.all.iter().filter(|d| d.placement.host == host);
        let set = own.cloned().chain([self.deployment]).collect();
        Ok((host, set))
    }
}

/// Whether one more function may run on this machine.
fn takes<'a>(
    host: &HostName,
    closed: Closed,
    s: &GlueSettings,
    fleet: &'a FleetFile,
    told: &Told,
) -> Result<&'a FleetHost, String> {
    let h = fleet.hosts.get(host).ok_or("it is not in the fleet")?;
    if !told.hosts.contains(host) {
        // it may run what the record does not say, and would lose it
        return Err(format!("there is no record of what {host} was told"));
    } else if h.draining {
        return Err("it takes nothing new".into());
    } else if h.spec != HostSpec::Node || !h.bind.ip().is_loopback() {
        return Err("only a node that publishes on loopback runs functions".into());
    }
    let here = told.all.iter().filter(|d| d.placement.host == *host);
    let functions = here.filter_map(|d| match &d.settings {
        Settings::Service(s) => s.closed.filter(|c| c.is_function()),
        Settings::Vllm(_) => None,
    });
    let memory = |c: Closed| u64::from(c.walls().memory_mib);
    let there: Vec<u64> = functions.map(memory).collect();
    if there.len() as u64 >= s.max_services.into() {
        return Err(format!("it has {} functions, the most it may", there.len()));
    }
    if there.iter().sum::<u64>() + memory(closed) > s.max_memory_mib.into() {
        return Err(format!(
            "its functions would need more than {} MiB",
            s.max_memory_mib
        ));
    }
    Ok(h)
}

impl Publication<'_> {
    /// The new service and its place, for whoever may add it without an administrator.
    ///
    /// It makes no plan for the machines and judges none. A plan says something of every service, and a publication may change only its own; so this gives back
    /// that one deployment and nothing of the others. The apply adds it to what the control told its nodes last, and sends that. It is asked inside the apply, in its
    /// one slot, so that two people can't each be the last to fit.
    ///
    /// `live`: every container the machines have, of anybody. Both only say which ports and names are free, and how many functions a machine has.
    ///
    /// Taking a function away is not in here. That needs an administrator, until it has rules of its own.
    pub fn place(&self, told: &Told, live: &[Live]) -> Result<Addition, GlueError> {
        let (service, entry) = glue_entry(self.function, self.image, self.settings)?;
        match self.catalogue.services.get(&service) {
            Some(e) if *e != entry => {
                return no(format!(
                    "{service} is published already, and is something else"
                ));
            }
            _ => {}
        }
        let name = deployment_name(&service, None, 0).map_err(|e| GlueError(e.to_string()))?;
        if told.all.iter().any(|d| d.name == name) {
            return no(format!("{name} is there already"));
        }
        if let Some(l) = live.iter().find(|l| l.deployment == name) {
            return no(format!(
                "a container on {} has the name {name} already",
                l.host
            ));
        }
        if self.settings.machines.is_empty() {
            return no("no machine is set for functions (`machines` in the settings)");
        }
        // the first machine that has room, in the order of the settings
        let mut why = vec![];
        for host in &self.settings.machines {
            match self.at(host, told, live) {
                Ok(placement) => {
                    let deployment = Deployment {
                        name,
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
                        placement,
                        policy: resting(),
                    };
                    let hosts = self.fleet.hosts_map();
                    let checked = validate_deployment(&hosts, &told.all, &deployment);
                    checked.map_err(|e| GlueError(e.to_string()))?;
                    let item = PlanItem {
                        name: deployment.name.clone(),
                        action: Action::Create,
                        host: host.clone(),
                        from: None,
                        to: Some(deployment.placement.clone()),
                        container: None,
                        leases: None,
                        reason: "published".into(),
                        interrupts: None,
                    };
                    return Ok(Addition {
                        deployment,
                        item,
                        closed: self.function.closed(),
                        limits: self.settings.clone(),
                    });
                }
                Err(e) => why.push(format!("{host}: {e}")),
            }
        }
        no(why.join("; "))
    }

    /// A place on this machine, or why there is none.
    fn at(&self, host: &HostName, told: &Told, live: &[Live]) -> Result<Placement, String> {
        let h = takes(
            host,
            self.function.closed(),
            self.settings,
            self.fleet,
            told,
        )?;
        if !self.answering.contains(host) {
            return Err("it does not answer, or is older than 0.6.0".into());
        }
        let here = || told.all.iter().filter(|d| d.placement.host == *host);
        // whoever holds a port, runs or not, keeps it; so does one that is pinned and has not come yet
        let pinned = self
            .fleet
            .pins
            .iter()
            .filter(|p| p.host == *host)
            .filter_map(|p| p.port);
        let held = live
            .iter()
            .filter(|l| l.host == *host)
            .filter_map(|l| l.port);
        let mut taken: BTreeSet<u16> = held.collect();
        taken.extend(
            here()
                .map(|d| d.placement.port)
                .chain(pinned)
                .map(Port::into_inner),
        );
        let mut range = h.ports.from.into_inner()..=h.ports.to.into_inner();
        let port = range
            .find(|p| !taken.contains(p))
            .ok_or("it has no free port")?;
        Ok(Placement {
            host: host.clone(),
            gpu: h.gpus.iter().map(|g| g.index).min().unwrap_or(0),
            port: Port::try_new(port).map_err(|e| e.to_string())?,
            bind: h.bind,
            cpu_only: h.gpus.is_empty(),
        })
    }
}

impl Told {
    /// What a machine was told to run, as the record has it.
    pub fn on<'a>(&'a self, host: &'a HostName) -> impl Iterator<Item = &'a Deployment> {
        self.all.iter().filter(move |d| d.placement.host == *host)
    }

    /// The deployments of this machine that run a model of a service of their own.
    pub fn models_on<'a>(&'a self, host: &'a HostName) -> impl Iterator<Item = &'a Deployment> {
        self.on(host)
            .filter(|d| matches!(&d.settings, Settings::Service(s) if s.model.is_some()))
    }
}

/// Where one more deployment goes that runs a model of a service of its own, without a plan for the machines: the step and the container.
///
/// As a published function it only adds: it says nothing of the other services, and the apply sends the machine its record with this one more. It is for a
/// service that needs no card (`gpu_memory_mib` 0), and for a machine that keeps models (`model_root`), answers, takes new things, and has fewer than `most`
/// deployments of models already. The machine need not have the model yet: the deployment is refused by the node until it has all of it.
///
/// `live`: every container the machines have, of anybody; with the record it says which ports and names are free.
pub fn place_model(
    w: &Wanted,
    fleet: &FleetFile,
    told: &Told,
    live: &[Live],
    answering: &BTreeSet<HostName>,
    most: usize,
) -> Result<(PlanItem, Deployment), GlueError> {
    let WantedEntry::Service(entry) = &w.entry else {
        return no("only a service of its own runs a model this way");
    };
    if entry.model.is_none() || w.weights.is_none() {
        return no(format!("{} says nothing of the models it takes", w.service));
    }
    if entry.gpu_memory_mib != 0 {
        return no(format!(
            "{} needs a card: a model for a card is started by an administrator's plan",
            w.service
        ));
    }
    if told.all.iter().any(|d| d.name == w.name) || live.iter().any(|l| l.deployment == w.name) {
        return no(format!("{} is there already", w.name));
    }
    let mut why = vec![];
    for (host, h) in &fleet.hosts {
        let refuse = |why: &mut Vec<String>, e: &str| why.push(format!("{host}: {e}"));
        if !told.hosts.contains(host) {
            refuse(&mut why, "there is no record of what it was told");
        } else if h.draining {
            refuse(&mut why, "it takes nothing new");
        } else if h.spec != HostSpec::Node {
            refuse(&mut why, "only a node runs models");
        } else if h.model_root.is_none() {
            refuse(&mut why, "it keeps no models (`model_root`)");
        } else if !answering.contains(host) {
            refuse(&mut why, "it does not answer");
        } else if told.models_on(host).count() >= most {
            refuse(
                &mut why,
                &format!("it runs {most} models already, the most it may"),
            );
        } else {
            let mut taken: BTreeSet<u16> = live
                .iter()
                .filter(|l| l.host == *host)
                .filter_map(|l| l.port)
                .collect();
            let pinned = fleet.pins.iter().filter(|p| p.host == *host);
            taken.extend(told.on(host).map(|d| d.placement.port.into_inner()));
            taken.extend(pinned.filter_map(|p| p.port).map(Port::into_inner));
            let free =
                (h.ports.from.into_inner()..=h.ports.to.into_inner()).find(|p| !taken.contains(p));
            let Some(port) = free else {
                refuse(&mut why, "it has no free port");
                continue;
            };
            let placement = Placement {
                host: host.clone(),
                gpu: h.gpus.iter().map(|g| g.index).min().unwrap_or(0),
                port: Port::try_new(port).map_err(|e| GlueError(e.to_string()))?,
                bind: h.bind,
                cpu_only: h.gpus.is_empty(),
            };
            let settings = crate::place::settings(w, 0, h.model_root.as_deref())
                .map_err(|e| GlueError(e.to_string()))?;
            let deployment = Deployment {
                name: w.name.clone(),
                service: w.service.clone(),
                image: w.image.clone(),
                settings,
                placement,
                policy: w.policy.clone(),
            };
            validate_deployment(&fleet.hosts_map(), &told.all, &deployment)
                .map_err(|e| GlueError(e.to_string()))?;
            let item = PlanItem {
                name: deployment.name.clone(),
                action: Action::Create,
                host: host.clone(),
                from: None,
                to: Some(deployment.placement.clone()),
                container: None,
                leases: None,
                reason: "model".into(),
                interrupts: None,
            };
            return Ok((item, deployment));
        }
    }
    no(why.join("; "))
}

/// A published function starts when a recipe calls it and ends when none does for a while, as `derive` has it for what no live recipe needs.
fn resting() -> Policy {
    Policy {
        kind: PolicyKind::OnDemand,
        idle_stop_minutes: std::num::NonZeroU32::new(30),
    }
}
