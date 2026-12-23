//! The pure diff of derived state against live state.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    ContainerId, ContainerState, Deployment, DeploymentName, GpuInfo, HostName, Live, Placed,
    Placement, PolicyKind, container_spec, requested_mib, spec_hash,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardBudgetDiff {
    pub host: HostName,
    pub gpu: u32,
    pub total_mib: u64,
    pub before_mib: u64,
    pub after_mib: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub fleet: String,
    pub items: Vec<PlanItem>,
    pub budgets: Vec<CardBudgetDiff>,
    /// Not ours: never stopped, replaced or deleted.
    pub foreign: Vec<Live>,
    pub warnings: Vec<String>,
    pub derived_hash: String,
    pub live_hash: String,
}

impl Plan {
    pub fn has_changes(&self) -> bool {
        self.items.iter().any(|i| i.action != Action::Keep)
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
        want.push((
            d.name.to_string(),
            spec_hash(&container_spec(d, Some(fleet))?)?,
        ));
    }
    let mut taken = vec![false; live.len()];
    let mut items = Vec::new();
    // (host, gpu) of deployments already running as planned, for the "before" budget
    let mut running = Vec::new();
    let mut unknown_port = Vec::new();
    for (d, (_, hash)) in deps.iter().zip(&want) {
        let ours =
            |i: &usize| live[*i].is_ours(fleet) && live[*i].deployment == d.name && !taken[*i];
        let found = (0..live.len())
            .filter(ours)
            .min_by_key(|i| live[*i].host != d.placement.host)
            .map(|i| (i, false))
            .or_else(|| {
                (0..live.len())
                    .find(|i| {
                        let l = &live[*i];
                        l.fleet.is_none()
                            && l.spec_hash.is_none()
                            && !taken[*i]
                            && (l.deployment == d.name
                                || (l.host == d.placement.host
                                    && l.port == Some(d.placement.port.into_inner())
                                    && l.image == d.image.to_string()))
                    })
                    .map(|i| (i, true))
            });
        // an on-demand one sleeps until somebody needs it, unless it is to take over from one of its name elsewhere
        let comes_back = |me: usize| {
            let elsewhere = |(n, l): (usize, &Live)| {
                n != me
                    && l.is_ours(fleet)
                    && l.deployment == d.name
                    && l.state == ContainerState::Running
            };
            d.policy.kind == PolicyKind::AlwaysOn || live.iter().enumerate().any(elsewhere)
        };
        let (action, from, reason, container) = match found {
            None => (Action::Create, None, "not running".to_string(), None),
            Some((i, adopt)) => {
                taken[i] = true;
                let l = &live[i];
                let runs = l.state == ContainerState::Running;
                // Docker names no port of a container that does not run
                if runs && l.port.is_none() {
                    unknown_port.push(l.deployment.to_string());
                }
                // shortcut: gpu and bind are not observable, so `from` assumes the planned ones
                let mut from = d.placement.clone();
                from.host = l.host.clone();
                if let Some(p) = l
                    .port
                    .filter(|_| runs)
                    .and_then(|p| crate::Port::try_new(p).ok())
                {
                    from.port = p;
                }
                let moved = from.host != d.placement.host || from.port != d.placement.port;
                let (a, why) = if adopt {
                    (
                        Action::Adopt,
                        "no spec-hash label; recreated with labels on apply --allow-moves",
                    )
                } else if moved {
                    (Action::Move, "placement differs")
                } else if !runs && comes_back(i) {
                    (Action::Update, "its container does not run")
                } else if l.spec_hash.as_deref() == Some(hash) {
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
        });
    }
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
                reason: "no longer required".into(),
            });
        } else {
            foreign.push(l.clone());
        }
    }
    items.sort_by(|a, b| (&a.name, &a.host).cmp(&(&b.name, &b.host)));
    foreign.sort_by(|a, b| (&a.host, &a.deployment).cmp(&(&b.host, &b.deployment)));

    let mut warnings = Vec::new();
    for n in &unknown_port {
        warnings.push(format!(
            "{n}: port unknown (old agent), moves cannot be detected"
        ));
    }
    for it in items.iter().filter(|i| i.action == Action::Create) {
        let Some(to) = &it.to else { continue };
        for f in foreign.iter().filter(|f| {
            f.deployment == it.name || (f.host == to.host && f.port == Some(to.port.into_inner()))
        }) {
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
        items,
        budgets,
        foreign,
        warnings,
        derived_hash,
        live_hash: digest(&lh)?,
    })
}
