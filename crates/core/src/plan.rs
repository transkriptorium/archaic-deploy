//! The pure diff of derived state against live state.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    ContainerId, ContainerState, Deployment, DeploymentName, GpuInfo, HostName, Live, Placed,
    Placement, PolicyKind, Refused, Settings, hash_of, requested_mib,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Create,
    Keep,
    Update,
    Move,
    Adopt,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanItem {
    pub name: DeploymentName,
    pub action: Action,
    pub host: HostName,
    pub from: Option<Placement>,
    pub to: Option<Placement>,
    /// The live container this item replaces or removes: the exact one, never re-matched.
    #[serde(default)]
    pub container: Option<ContainerId>,
    pub leases: Option<u32>,
    pub reason: String,
    /// Of an `Update`: why the old container has to stop first. `None`: the new one runs beside it until it is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupts: Option<Interrupts>,
}

/// Why two containers of one deployment cannot run side by side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "why")]
pub enum Interrupts {
    /// The card has not room for both: so much is missing.
    NoRoom { missing_mib: u64 },
    /// The hosts file gives the service this port, or no other one of the range is free.
    SamePort,
    /// Both would write to the same folder.
    SharedFolder,
    /// Its node is of a time that always stops the old one first.
    OldNode,
    /// Whoever applies the plan wants it so.
    Asked,
}

impl std::fmt::Display for Interrupts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoRoom { missing_mib } => write!(f, "{missing_mib} MiB short of room for both"),
            Self::SamePort => write!(
                f,
                "both would need the same port: it is pinned, or no other is free"
            ),
            Self::SharedFolder => write!(f, "both would write to one folder"),
            Self::OldNode => write!(f, "its node is of a version that stops the old one first"),
            Self::Asked => write!(f, "asked for"),
        }
    }
}

impl PlanItem {
    /// Whether the new container starts while the old one still works: a move to another machine, and a change with a port of
    /// its own.
    pub fn beside(&self) -> bool {
        let Some((from, to)) = self.from.as_ref().zip(self.to.as_ref()) else {
            return false;
        };
        match self.action {
            Action::Move => from.host != to.host,
            Action::Update => self.interrupts.is_none() && from.port != to.port,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardBudgetDiff {
    pub host: HostName,
    pub gpu: u32,
    pub total_mib: u64,
    pub before_mib: u64,
    pub after_mib: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    pub name: DeploymentName,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub fleet: String,
    /// Recipes that the catalogue cannot serve. The plan is for the others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<Refused>,
    /// What the plan would start or change, and does not, because of a refused recipe: with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Waiting>,
    /// Published functions whose entry is missing in the catalogue. They stay as they are; put the entry back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub without_entry: Vec<DeploymentName>,
    pub items: Vec<PlanItem>,
    pub budgets: Vec<CardBudgetDiff>,
    /// Not ours: never stopped, replaced or deleted.
    pub foreign: Vec<Live>,
    pub warnings: Vec<String>,
    pub derived_hash: String,
    pub live_hash: String,
}

impl Plan {
    /// Published functions that run, and whose entry the catalogue lacks: they stay as they are.
    pub fn without_entry(&mut self, missing: Vec<DeploymentName>) {
        self.items
            .retain(|i| i.action != Action::Delete || !missing.contains(&i.name));
        self.without_entry = missing;
    }

    /// The plan when recipes were refused. What such a recipe needs and what runs stays exactly as it runs, also when others need it
    /// too: it is named in `left_alone`, and a change that others want of it waits. The other deletions stay in the plan and say
    /// that they wait, as what the recipe needs may be what replaces them. So whoever needs the place of something that stays has
    /// to wait too, and is taken out with the reason: started all the same, it would fail there. `placed`, `live` and `outside` are
    /// those that the plan was made of.
    pub fn refuse(
        &mut self,
        mut refused: Vec<Refused>,
        placed: &Placed,
        live: &[Live],
        outside: &BTreeMap<(HostName, u32), u64>,
    ) {
        if refused.is_empty() {
            return;
        }
        let ours = |l: &&Live| l.state == ContainerState::Running && l.is_ours(&self.fleet);
        let run: BTreeSet<&DeploymentName> =
            live.iter().filter(ours).map(|l| &l.deployment).collect();
        for r in &mut refused {
            let needed = run.iter().filter(|n| r.needs(n));
            r.left_alone = needed.map(|n| (*n).clone()).collect();
        }
        let left = |n: &DeploymentName| refused.iter().find(|r| r.left_alone.contains(n));
        let mut waiting = Vec::new();
        for i in &self.items {
            if let (Action::Update | Action::Move, Some(r)) = (i.action, left(&i.name)) {
                waiting.push(Waiting {
                    name: i.name.clone(),
                    why: format!(
                        "is to be changed ({}), and stays as it runs as long as recipe {}, which needs it, is refused",
                        i.reason, r.recipe
                    ),
                });
            }
        }
        // it only looks unneeded; a container that another one of its own deployment replaced is no such thing
        let planned: BTreeSet<DeploymentName> = self
            .items
            .iter()
            .filter(|i| i.action != Action::Delete)
            .map(|i| i.name.clone())
            .collect();
        let unneeded = |i: &PlanItem| {
            i.action == Action::Delete && !planned.contains(&i.name) && left(&i.name).is_some()
        };
        let spared: BTreeSet<DeploymentName> = self
            .items
            .iter()
            .filter(|i| unneeded(i))
            .map(|i| i.name.clone())
            .collect();
        self.items
            .retain(|i| !unneeded(i) && !waiting.iter().any(|w| w.name == i.name));
        let names: Vec<&str> = refused.iter().map(|r| r.recipe.as_str()).collect();
        let names = names.join(", ");
        for i in self.items.iter_mut().filter(|i| i.action == Action::Delete) {
            i.reason += &format!("; stays as long as a recipe is refused ({names})");
        }
        // what is still there and would otherwise go
        let kept: Vec<&Live> = live
            .iter()
            .filter(|l| l.state == ContainerState::Running && l.is_ours(&self.fleet))
            .filter(|l| {
                let id = |i: &PlanItem| {
                    i.action == Action::Delete && i.container.as_ref() == Some(&l.id)
                };
                self.items.iter().any(id)
                    || spared.contains(&l.deployment)
                    || waiting.iter().any(|w| w.name == l.deployment)
            })
            .collect();
        let starts = |i: &PlanItem| matches!(i.action, Action::Create | Action::Move);
        for b in &placed.budgets {
            let here: Vec<&&Live> = kept.iter().filter(|l| l.host == b.host).collect();
            if here.is_empty() {
                continue;
            }
            let who: Vec<&str> = here.iter().map(|l| l.deployment.as_ref()).collect();
            let own: Vec<(&PlanItem, u64)> = self
                .items
                .iter()
                .filter(|i| starts(i))
                .filter_map(|i| {
                    let d = placed.deployments.iter().find(|d| d.name == i.name)?;
                    let at = (&d.placement.host, d.placement.gpu) == (&b.host, b.gpu);
                    (at && !d.placement.cpu_only && d.policy.kind == PolicyKind::AlwaysOn)
                        .then(|| (i, mib(d, b.total_mib)))
                })
                .collect();
            let new: u64 = own.iter().map(|o| o.1).sum();
            let other = outside.get(&(b.host.clone(), b.gpu)).copied().unwrap_or(0);
            let mut used = b.always_on_mib.saturating_sub(new) + other;
            for (i, need) in own {
                if need > 0 && used + need > b.total_mib {
                    waiting.push(Waiting {
                        name: i.name.clone(),
                        why: format!(
                            "needs {need} MiB on {} gpu{}, where {} MiB are free while {} stays because of a refused recipe ({names})",
                            b.host, b.gpu, b.total_mib.saturating_sub(used), who.join(", ")
                        ),
                    });
                } else {
                    used += need;
                }
            }
        }
        for i in self.items.iter().filter(|i| starts(i)) {
            let Some(to) = &i.to else { continue };
            let known = waiting.iter().any(|w| w.name == i.name);
            if let Some(l) = kept.iter().find(|l| !known && l.holds(&to.host, to.port)) {
                waiting.push(Waiting {
                    name: i.name.clone(),
                    why: format!(
                        "needs port {} of {}, which {} has while it stays because of a refused recipe ({names})",
                        to.port, to.host, l.deployment
                    ),
                });
            }
        }
        self.items
            .retain(|i| !(starts(i) && waiting.iter().any(|w| w.name == i.name)));
        self.waiting = waiting;
        self.refused = refused;
    }

    pub fn has_changes(&self) -> bool {
        self.items.iter().any(|i| i.action != Action::Keep)
    }

    /// These nodes are of a version before 0.6.0, which sends no `VERSION_HEADER`: they stop the old container first, whatever a
    /// plan says. So the plan has to say it.
    pub fn on_old_nodes(&mut self, old: &BTreeSet<HostName>) {
        for i in self.items.iter_mut() {
            if i.action == Action::Update && i.beside() && old.contains(&i.host) {
                i.interrupts = Some(Interrupts::OldNode);
            }
        }
    }

    /// Whoever applies the plan wants the old container of `name` to stop first, also when both would fit. `false`: nothing of
    /// that name is replaced on its machine.
    pub fn stop_first(&mut self, name: &DeploymentName) -> bool {
        let mut all = self.items.iter_mut();
        let Some(i) = all.find(|i| i.name == *name && i.action == Action::Update) else {
            return false;
        };
        i.interrupts.get_or_insert(Interrupts::Asked);
        true
    }
}

fn digest<T: Serialize>(v: &T) -> Result<String, serde_json::Error> {
    Ok(Sha256::digest(serde_json::to_vec(v)?)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn mib(d: &Deployment, total_mib: u64) -> u64 {
    let g = GpuInfo {
        index: d.placement.gpu,
        total_mib,
        free_mib: 0,
        holders: vec![],
    };
    requested_mib(d, &g)
}

/// Says of each update why the old container has to stop first, if it has to. All that change on one card are there twice at the
/// same time, so each one that fits takes its room from the next.
fn interruptions(
    items: &mut [PlanItem],
    deps: &[&Deployment],
    live: &[Live],
    placed: &Placed,
    nvml: &BTreeMap<(HostName, u32), u64>,
) {
    let mut both: BTreeMap<(HostName, u32), u64> = BTreeMap::new();
    for it in items.iter_mut().filter(|i| i.action == Action::Update) {
        let (Some(from), Some(to)) = (&it.from, &it.to) else {
            continue;
        };
        let runs =
            |l: &Live| Some(&l.id) == it.container.as_ref() && l.state == ContainerState::Running;
        let Some(d) = deps.iter().find(|d| d.name == it.name) else {
            continue;
        };
        // one that does not run is in nobody's way
        if !live.iter().any(runs) {
            continue;
        }
        let mounts = match &d.settings {
            Settings::Vllm(s) => &s.mounts,
            Settings::Service(s) => &s.mounts,
        };
        let card = (to.host.clone(), to.gpu);
        let budget = placed
            .budgets
            .iter()
            .find(|b| (&b.host, b.gpu) == (&to.host, to.gpu));
        let missing = budget.map_or(0, |b| {
            let own = mib(d, b.total_mib);
            // an on-demand one is not in the sum
            let asleep = if d.policy.kind == PolicyKind::AlwaysOn {
                0
            } else {
                own
            };
            let more = both.get(&card).copied().unwrap_or(0) + own + asleep;
            let used = b.always_on_mib + nvml.get(&card).copied().unwrap_or(0) + more;
            used.saturating_sub(b.total_mib)
        });
        it.interrupts = if from.port == to.port {
            Some(Interrupts::SamePort)
        } else if mounts.iter().any(|m| !m.read_only && !m.scratch) {
            Some(Interrupts::SharedFolder)
        } else if missing > 0 {
            Some(Interrupts::NoRoom {
                missing_mib: missing,
            })
        } else {
            let own = budget.map_or(0, |b| mib(d, b.total_mib));
            *both.entry(card).or_default() += own;
            None
        };
    }
}

pub fn make_plan(
    fleet: &str,
    placed: &Placed,
    live: &[Live],
    leases: Option<&BTreeMap<DeploymentName, u32>>,
    nvml: &BTreeMap<(HostName, u32), u64>,
) -> Result<Plan, serde_json::Error> {
    let mut deps: Vec<&Deployment> = placed.deployments.iter().collect();
    deps.sort_by(|a, b| a.name.cmp(&b.name));
    let mut want = Vec::new();
    for d in &deps {
        want.push((d.name.to_string(), hash_of(d)?));
    }
    let mut taken = vec![false; live.len()];
    let mut items = Vec::new();
    // (host, gpu) of deployments already running as planned, for the "before" budget
    let mut running = Vec::new();
    let mut unknown_port = Vec::new();
    let mut dead = Vec::new();
    for (d, (_, hash)) in deps.iter().zip(&want) {
        let ours =
            |i: &usize| live[*i].is_ours(fleet) && live[*i].deployment == d.name && !taken[*i];
        let found = (0..live.len())
            .filter(ours)
            .min_by_key(|i| {
                let l = &live[*i];
                (
                    l.host != d.placement.host,
                    l.spec_hash.as_ref() != Some(hash),
                    l.state != ContainerState::Running,
                )
            })
            .map(|i| (i, false))
            .or_else(|| {
                (0..live.len())
                    .find(|i| {
                        let l = &live[*i];
                        l.fleet.is_none()
                            && l.spec_hash.is_none()
                            && !taken[*i]
                            && (l.deployment == d.name
                                || (l.holds(&d.placement.host, d.placement.port)
                                    && l.image == d.image.to_string()))
                    })
                    .map(|i| (i, true))
            });
        let (action, from, reason, container) = match found {
            None => (Action::Create, None, "not running".to_string(), None),
            Some((i, adopt)) => {
                taken[i] = true;
                let l = &live[i];
                if l.port.is_none() {
                    unknown_port.push(l.deployment.to_string());
                }
                // shortcut: gpu and bind are not observable, so `from` assumes the planned ones
                let mut from = d.placement.clone();
                from.host = l.host.clone();
                if let Some(p) = l.port.and_then(|p| crate::Port::try_new(p).ok()) {
                    from.port = p;
                }
                // with the port of now its hash is that of the same content: only the port changes, by a pin
                let same = || {
                    let mut d = (*d).clone();
                    d.placement.port = from.port;
                    hash_of(&d).is_ok_and(|h| l.spec_hash.as_ref() == Some(&h))
                };
                let moved = from.host != d.placement.host
                    || from.port != d.placement.port && (l.spec_hash.is_none() || same());
                let (a, why) = if adopt {
                    (
                        Action::Adopt,
                        "no spec-hash label; recreated with labels on apply --allow-moves",
                    )
                } else if moved {
                    (Action::Move, "placement differs")
                } else if l.spec_hash.as_deref() == Some(hash) {
                    if matches!(l.state, ContainerState::Exited { .. })
                        && d.policy.kind == PolicyKind::AlwaysOn
                    {
                        dead.push(d.name.to_string());
                    }
                    (Action::Keep, "unchanged")
                } else {
                    (Action::Update, "spec differs")
                };
                if matches!(a, Action::Keep | Action::Update | Action::Adopt) {
                    running.push(d.name.clone());
                }
                (a, Some(from), why.to_string(), Some(l.id.clone()))
            }
        };
        items.push(PlanItem {
            name: d.name.clone(),
            action,
            host: d.placement.host.clone(),
            from,
            to: Some(d.placement.clone()),
            container,
            leases: None,
            reason,
            interrupts: None,
        });
    }
    interruptions(&mut items, &deps, live, placed, nvml);
    let mut foreign = Vec::new();
    for (i, l) in live.iter().enumerate() {
        if taken[i] {
            continue;
        }
        if l.is_ours(fleet) {
            items.push(PlanItem {
                name: l.deployment.clone(),
                action: Action::Delete,
                host: l.host.clone(),
                from: None,
                to: None,
                container: Some(l.id.clone()),
                leases: None,
                reason: match want
                    .iter()
                    .any(|(n, _)| *n == l.deployment.as_ref() as &str)
                {
                    true => "replaced by another container of it".into(),
                    false => "no longer required".into(),
                },
                interrupts: None,
            });
        } else {
            foreign.push(l.clone());
        }
    }
    items.sort_by(|a, b| (&a.name, &a.host).cmp(&(&b.name, &b.host)));
    foreign.sort_by(|a, b| (&a.host, &a.deployment).cmp(&(&b.host, &b.deployment)));

    let mut warnings = Vec::new();
    // no reason of an item: those are compared, and this may change at any time
    for n in &dead {
        warnings.push(format!(
            "{n}: its container does not run; apply starts it again once, unless a server or a node looks after it"
        ));
    }
    for n in &unknown_port {
        warnings.push(format!(
            "{n}: port unknown (old agent), moves cannot be detected"
        ));
    }
    for it in items.iter().filter(|i| i.action == Action::Create) {
        let Some(to) = &it.to else { continue };
        for f in foreign
            .iter()
            .filter(|f| f.deployment == it.name || f.holds(&to.host, to.port))
        {
            let owner = f
                .fleet
                .as_ref()
                .map_or("not archaic-deploy".to_string(), |x| format!("fleet {x}"));
            warnings.push(format!(
                "create {} on {}:{} conflicts with foreign container {} ({owner})",
                it.name, to.host, to.port, f.id.0
            ));
        }
    }
    match leases {
        None => warnings.push("leases cannot be checked (no --server)".to_string()),
        Some(m) => {
            for it in items.iter_mut().filter(|i| i.action != Action::Create) {
                let n = m.get(&it.name).copied().unwrap_or(0);
                it.leases = Some(n);
                if n > 0 {
                    warnings.push(format!("{} holds {n} active lease(s)", it.name));
                }
            }
        }
    }

    let mut budgets = Vec::new();
    for c in &placed.budgets {
        let before: u64 = deps
            .iter()
            .filter(|d| {
                d.placement.host == c.host
                    && d.placement.gpu == c.gpu
                    && d.policy.kind == PolicyKind::AlwaysOn
                    && running.contains(&d.name)
            })
            .map(|d| mib(d, c.total_mib))
            .sum();
        let other = nvml.get(&(c.host.clone(), c.gpu)).copied().unwrap_or(0);
        if other > 0 && c.always_on_mib + other > c.total_mib {
            warnings.push(format!(
                "{} gpu {}: {other} MiB used outside archaic-deploy; {} MiB planned of {} MiB",
                c.host, c.gpu, c.always_on_mib, c.total_mib
            ));
        }
        budgets.push(CardBudgetDiff {
            host: c.host.clone(),
            gpu: c.gpu,
            total_mib: c.total_mib,
            before_mib: before,
            after_mib: c.always_on_mib,
        });
    }
    budgets.sort_by(|a, b| (&a.host, a.gpu).cmp(&(&b.host, b.gpu)));

    // want is sorted by name already
    let derived_hash = digest(&want)?;
    let mut lh: Vec<(String, String, String)> = live
        .iter()
        .filter(|l| l.is_ours(fleet))
        .map(|l| {
            (
                l.deployment.to_string(),
                l.host.to_string(),
                l.spec_hash.clone().unwrap_or_default(),
            )
        })
        .collect();
    lh.sort();
    Ok(Plan {
        fleet: fleet.to_string(),
        refused: vec![],
        waiting: vec![],
        without_entry: vec![],
        items,
        budgets,
        foreign,
        warnings,
        derived_hash,
        live_hash: digest(&lh)?,
    })
}
