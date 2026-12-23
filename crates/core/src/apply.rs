//! `apply`: the step that changes machines. Only this fleet's containers are ever stopped.
//! The CLI and the node both call it; neither prints from here, they get an `ApplyStep` per change.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    Action, Catalogue, ContainerState, Deployment, DeploymentName, DeploymentsFile, Expect,
    FleetFile, GpuInfo, Host, HostName, Live, Manager, Placed, Plan, PlanItem, PolicyKind, Probe,
    Readiness, RecipeReqs, State, Status, SystemClock, Timing, Wanted, check_fit, container_spec,
    current_from_live, derive, evaluate, place, requested_mib,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type R<T> = Result<T, String>;

pub struct ApplyOpts {
    pub allow_moves: bool,
    pub force_leases: bool,
    /// Services that stay and need not be ready before something is stopped.
    pub proceed_without: BTreeSet<DeploymentName>,
    pub wait: Duration,
    pub poll: Duration,
}

/// Why an item was left alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Skip {
    NeedsAllowMoves,
    HoldsLeases {
        n: u32,
    },
    /// Leases appeared while the replacements were starting, so the old container stays.
    LateLeases {
        n: u32,
    },
}

impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsAllowMoves => write!(f, "needs --allow-moves"),
            Self::HoldsLeases { n } => {
                write!(f, "holds {n} active lease(s), needs --force-leases")
            }
            Self::LateLeases { n } => write!(f, "{n} lease(s) appeared"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fail {
    /// The replacement did not start; this item's old container is already stopped.
    Down(String),
    /// The replacements were not ready in time; this item stays down unless one reported ready.
    DownUnlessReady,
    /// The apply stopped before this item was touched; what ran before still runs.
    NotStarted(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepOutcome {
    Stopped,
    Started,
    Ready,
    /// A start's state changed while waiting.
    Progress {
        state: State,
        why: Option<String>,
    },
    Skipped(Skip),
    LeftOnDemand,
    Failed(Fail),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyStep {
    pub name: DeploymentName,
    pub host: HostName,
    pub action: Action,
    pub outcome: StepOutcome,
}

/// `skipped`: something was left alone. `ready`: every start became ready (true when there was
/// nothing to start); false means the old containers that were to follow were not stopped.
/// The CLI exits 1 when `skipped` or not `ready`.
pub struct ApplySummary {
    pub skipped: bool,
    pub ready: bool,
}

pub fn state_str(s: State) -> String {
    format!("{s:?}").to_lowercase()
}

/// `name: state` with the last failure after it, as the wait has always printed it.
pub fn state_line(name: &str, s: State, why: Option<&str>) -> String {
    format!(
        "{name}: {}{}",
        state_str(s),
        why.map_or(String::new(), |w| format!(": {w}"))
    )
}

/// Where `wait_ready` reads states from; one poll may first nudge a manager that nothing else drives.
#[async_trait]
pub trait StatusSource: Sync {
    async fn poll(&self) -> R<Vec<Status>>;
}

#[async_trait]
impl StatusSource for Manager {
    async fn poll(&self) -> R<Vec<Status>> {
        self.reconcile().await;
        Ok(self.statuses())
    }
}

/// Polls until every target is ready or failed; true when all are ready. `sink` hears each state change.
/// Generic over `sink`, so the future is `Send` exactly when the sink is.
pub async fn wait_ready(
    src: &dyn StatusSource,
    names: &[String],
    poll: Duration,
    limit: Duration,
    sink: &mut impl FnMut(&str, State, Option<&str>),
) -> R<bool> {
    let deadline = tokio::time::Instant::now() + limit;
    let mut seen: BTreeMap<String, State> = BTreeMap::new();
    loop {
        let all = src.poll().await?;
        let mut done = true;
        let mut ready = true;
        for n in names {
            let s = all
                .iter()
                .find(|s| s.name.as_ref() as &str == n)
                .ok_or(format!("unknown deployment {n}"))?;
            if seen.insert(n.clone(), s.state) != Some(s.state) {
                sink(n, s.state, s.last_failure.as_deref());
            }
            if s.state == State::Stopped {
                return Err(format!("{n} is stopped"));
            }
            done &= matches!(s.state, State::Ready | State::Failed);
            ready &= s.state == State::Ready;
        }
        if done {
            return Ok(ready);
        }
        if tokio::time::Instant::now() >= deadline {
            let stuck: Vec<String> = seen
                .iter()
                .filter(|(_, s)| !matches!(s, State::Ready | State::Failed))
                .map(|(n, s)| format!("{n} ({})", state_str(*s)))
                .collect();
            return Err(format!(
                "gave up after {}s waiting for: {}",
                limit.as_secs(),
                stuck.join(", ")
            ));
        }
        tokio::time::sleep(poll).await;
    }
}

/// A saved plan must still describe the world it was made in.
pub fn check_fresh(saved: &Plan, now: &Plan) -> R<()> {
    if saved.derived_hash != now.derived_hash {
        return Err("plan is stale: derived state changed".into());
    }
    if saved.live_hash != now.live_hash {
        return Err("plan is stale: live state changed".into());
    }
    let bare = |p: &Plan| -> Vec<PlanItem> {
        p.items
            .iter()
            .cloned()
            .map(|mut i| {
                i.leases = None;
                i
            })
            .collect()
    };
    if bare(saved) != bare(now) {
        return Err("plan is stale: the planned items differ".into());
    }
    Ok(())
}

/// Requirements, catalogue and fleet to a placed, validated deployments file; no I/O.
/// A deployment `live` already runs keeps its card while it still fits.
pub fn derive_placed(
    reqs: &[RecipeReqs],
    cat: &Catalogue,
    fleet: &FleetFile,
    live: &[Live],
) -> R<(DeploymentsFile, Placed)> {
    let wanted = derive(reqs, cat, fleet).map_err(|e| e.to_string())?;
    place_checked(&wanted, fleet, &current_from_live(&wanted, fleet, live))
}

/// `place` (keeping `current` where it still fits), then the per-card fit and file checks
/// `derive_placed` runs: for a caller that narrows the wanted set first, as a control does.
pub fn place_checked(
    wanted: &[Wanted],
    fleet: &FleetFile,
    current: &[Deployment],
) -> R<(DeploymentsFile, Placed)> {
    let placed = place(wanted, fleet, current).map_err(|e| e.to_string())?;
    // Each deployment must fit beside the other always-on ones on its card.
    for d in &placed.deployments {
        // a card-less slot has no budget; check_fit refuses it for vLLM or a MiB-asking service
        if d.placement.cpu_only {
            check_fit(d, &[]).map_err(|e| format!("{}: {e}", d.name))?;
            continue;
        }
        let b = placed
            .budgets
            .iter()
            .find(|b| b.host == d.placement.host && b.gpu == d.placement.gpu)
            .ok_or_else(|| format!("{}: its card is not in the budgets", d.name))?;
        let mut card = GpuInfo {
            index: b.gpu,
            total_mib: b.total_mib,
            free_mib: b.total_mib,
            holders: vec![],
        };
        if d.policy.kind == PolicyKind::AlwaysOn {
            card.free_mib -= b.always_on_mib - requested_mib(d, &card);
        } else {
            card.free_mib -= b.always_on_mib;
        }
        check_fit(d, &[card]).map_err(|e| format!("{}: {e}", d.name))?;
    }
    let file = DeploymentsFile {
        fleet: Some(fleet.fleet.clone()),
        hosts: fleet.hosts_map(),
        deployments: placed.deployments.clone(),
    };
    // The rendered text must be what `check` and `up` will accept.
    let yaml = serde_yaml::to_string(&file).map_err(|e| e.to_string())?;
    DeploymentsFile::from_yaml(&yaml).map_err(|e| format!("rendered file is invalid: {e}"))?;
    Ok((file, placed))
}

/// The exact container the plan recorded for an item, on the host it was read from.
fn victim<'a>(live: &'a [Live], it: &PlanItem) -> Option<&'a Live> {
    let host = it.from.as_ref().map_or(&it.host, |f| &f.host);
    let id = it.container.as_ref()?;
    live.iter().find(|l| l.id == *id && l.host == *host)
}

fn step(it: &PlanItem, host: &HostName, outcome: StepOutcome) -> ApplyStep {
    ApplyStep {
        name: it.name.clone(),
        host: host.clone(),
        action: it.action,
        outcome,
    }
}

/// Steps go down a channel, so the caller prints each as it happens on its own task.
pub type Sink = tokio::sync::mpsc::UnboundedSender<ApplyStep>;

/// Stops each item's container, one by one; a failure names what is already down.
async fn stop_items(
    items: &[&PlanItem],
    plan: &Plan,
    live: &[Live],
    hosts: &BTreeMap<HostName, Arc<dyn Host>>,
    stopped: &mut Vec<String>,
    sink: &Sink,
) -> R<()> {
    let tell = |s: ApplyStep| {
        let _ = sink.send(s);
    };
    for it in items {
        let Some(l) = victim(live, it) else {
            continue;
        };
        // The fleet label must match, or it is an unlabelled adoption.
        let adopt = it.action == Action::Adopt;
        let r = if !(l.is_ours(&plan.fleet) || (adopt && l.fleet.is_none())) {
            Err(format!("refused to stop {} (not this fleet's)", l.id.0))
        } else {
            match hosts.get(&l.host) {
                Some(h) => h
                    .stop(&l.id)
                    .await
                    .map_err(|e| format!("host {}: {e}", l.host)),
                None => Err(format!("host {}: not configured", l.host)),
            }
        };
        if let Err(e) = r {
            return Err(if stopped.is_empty() {
                e
            } else {
                format!("{e}; already stopped and down: {}", stopped.join(", "))
            });
        }
        stopped.push(format!("{} on {}", it.name, l.host));
        tell(step(it, &l.host, StepOutcome::Stopped));
    }
    Ok(())
}

/// Waits until every one of `kept` answers as declared. An earlier apply may have started it and given up, and what is about
/// to stop may be doing its work until then. It only asks: nothing is started or stopped by it, whatever it finds.
async fn kept_ready(
    kept: Vec<&Deployment>,
    probe: &dyn Probe,
    poll: Duration,
    deadline: tokio::time::Instant,
    tell: impl Fn(&Deployment, State, Option<String>),
) -> R<()> {
    let mut waiting: Vec<(&Deployment, Option<State>)> =
        kept.into_iter().map(|d| (d, None)).collect();
    loop {
        for (d, told) in &mut waiting {
            let seen = probe.probe(&d.placement.url(), d.service).await;
            let (state, why) = match evaluate(&Expect::of(d), &seen) {
                Readiness::Ready => (State::Ready, None),
                Readiness::Loading => (State::Loading, None),
                Readiness::Down => (State::Starting, None),
                Readiness::Mismatch(m) => (State::Failed, Some(m)),
            };
            if *told != Some(state) {
                tell(d, state, why);
                *told = Some(state);
            }
        }
        waiting.retain(|(_, s)| *s != Some(State::Ready));
        let failed = |(_, s): &(&Deployment, Option<State>)| *s == Some(State::Failed);
        if waiting.is_empty() {
            return Ok(());
        }
        let over = tokio::time::Instant::now() >= deadline;
        if over || waiting.iter().all(failed) {
            let names: Vec<String> = waiting
                .iter()
                .map(|(d, s)| format!("{} ({})", d.name, s.map(state_str).unwrap_or_default()))
                .collect();
            return Err(format!(
                "nothing more was stopped: kept from an earlier apply and not ready: {}",
                names.join(", ")
            ));
        }
        tokio::time::sleep(poll).await;
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn apply_items(
    plan: &Plan,
    file: &DeploymentsFile,
    live: &[Live],
    hosts: &BTreeMap<HostName, Arc<dyn Host>>,
    probe: Arc<dyn Probe>,
    o: &ApplyOpts,
    late_leases: &(dyn Fn() -> BoxFuture<'static, R<BTreeMap<DeploymentName, u32>>> + Send + Sync),
    sink: &Sink,
) -> R<ApplySummary> {
    let tell = |s: ApplyStep| {
        let _ = sink.send(s);
    };
    let fleet = plan.fleet.as_str();
    let deadline = tokio::time::Instant::now() + o.wait;
    let changing = |i: &&PlanItem| !matches!(i.action, Action::Keep | Action::Create);
    let unknown: Vec<String> = plan
        .items
        .iter()
        .filter(changing)
        .filter(|i| i.leases.is_none())
        .map(|i| i.name.to_string())
        .collect();
    if !unknown.is_empty() && !o.force_leases {
        return Err(format!(
            "lease counts unknown: run with --server or --force-leases (refused: {})",
            unknown.join(", ")
        ));
    }
    let mut skipped = false;
    let (mut starts, mut deletes): (Vec<&PlanItem>, Vec<&PlanItem>) = (vec![], vec![]);
    for it in plan.items.iter().filter(|i| i.action != Action::Keep) {
        let why = if matches!(it.action, Action::Move | Action::Adopt) && !o.allow_moves {
            Some(Skip::NeedsAllowMoves)
        } else if it.action != Action::Create && it.leases.unwrap_or(0) > 0 && !o.force_leases {
            Some(Skip::HoldsLeases {
                n: it.leases.unwrap_or(0),
            })
        } else {
            None
        };
        match why {
            Some(why) => {
                skipped = true;
                tell(step(it, &it.host, StepOutcome::Skipped(why)));
            }
            None if it.action == Action::Delete => deletes.push(it),
            None => starts.push(it),
        }
    }
    let on_demand = |i: &PlanItem| {
        file.deployments
            .iter()
            .any(|x| x.name == i.name && x.policy.kind != PolicyKind::AlwaysOn)
    };
    let (left, starts): (Vec<&PlanItem>, Vec<&PlanItem>) = starts
        .into_iter()
        .partition(|i| i.action == Action::Create && on_demand(i));
    for it in &left {
        tell(step(it, &it.host, StepOutcome::LeftOnDemand));
    }
    // Nothing is touched when a start would land on a container that is not ours.
    for it in &starts {
        let Some(to) = &it.to else { continue };
        let cname = file
            .deployments
            .iter()
            .find(|x| x.name == it.name)
            .and_then(|x| container_spec(x, None).ok())
            .map(|s| s.name);
        if let Some(f) = plan.foreign.iter().find(|f| {
            f.deployment == it.name
                || cname.as_deref().is_some_and(|n| n == f.name)
                || (f.host == to.host && f.port == Some(to.port.into_inner()))
        }) {
            return Err(format!(
                "refused: {} on {}:{} collides with foreign container {} ({}); nothing was changed",
                it.name, to.host, to.port, f.id.0, f.deployment
            ));
        }
    }
    // A move to another host starts beside the old container; everything else shares the old
    // container's name, so the old one must go first.
    let cross = |i: &&PlanItem| {
        i.action == Action::Move
            && i.from
                .as_ref()
                .zip(i.to.as_ref())
                .is_some_and(|(f, t)| f.host != t.host)
    };
    let (beside, first): (Vec<&PlanItem>, Vec<&PlanItem>) = starts
        .iter()
        .copied()
        .filter(|i| i.action != Action::Create)
        .partition(cross);
    let mut stopped = Vec::new();
    stop_items(&first, plan, live, hosts, &mut stopped, sink).await?;
    let ask = probe.clone();
    let started: R<bool> = async {
        if starts.is_empty() {
            return Ok(true);
        }
        let sub = DeploymentsFile {
            deployments: file
                .deployments
                .iter()
                .filter(|x| starts.iter().any(|i| i.name == x.name))
                .cloned()
                .collect(),
            ..file.clone()
        };
        let timing = Timing {
            // `wait_ready` alone ends the wait: a second clock would now and then stop what still loads
            start_timeout_secs: u64::MAX,
            ..Timing::default()
        };
        let m = Arc::new(Manager::new(
            hosts.clone(),
            file.hosts.clone(),
            probe,
            Arc::new(SystemClock),
            timing,
        ));
        m.set_fleet(Some(fleet.to_string()));
        m.apply(&sub).await.map_err(|e| e.to_string())?;
        for x in sub
            .deployments
            .iter()
            .filter(|x| x.policy.kind != PolicyKind::AlwaysOn)
        {
            m.start(&x.name)
                .await
                .map_err(|e| format!("{}: {e}", x.name))?;
        }
        for it in &starts {
            tell(step(
                it,
                &it.to.as_ref().map_or(&it.host, |t| &t.host).clone(),
                StepOutcome::Started,
            ));
        }
        let names: Vec<String> = sub.deployments.iter().map(|x| x.name.to_string()).collect();
        let mut progress = |n: &str, state: State, why: Option<&str>| {
            if let Some(it) = starts.iter().find(|i| i.name.as_ref() as &str == n) {
                let host = it.to.as_ref().map_or(&it.host, |t| &t.host);
                let why = why.map(String::from);
                tell(step(it, host, StepOutcome::Progress { state, why }));
            }
        };
        let ready = wait_ready(m.as_ref(), &names, o.poll, o.wait, &mut progress).await?;
        if ready {
            for it in &starts {
                tell(step(
                    it,
                    it.to.as_ref().map_or(&it.host, |t| &t.host),
                    StepOutcome::Ready,
                ));
            }
        }
        Ok(ready)
    }
    .await;
    let ready = match started {
        Ok(r) => r,
        Err(e) => {
            for it in &first {
                tell(step(
                    it,
                    &it.host,
                    StepOutcome::Failed(Fail::Down(e.clone())),
                ));
            }
            return Err(e);
        }
    };
    if !ready {
        for it in &first {
            tell(step(
                it,
                &it.host,
                StepOutcome::Failed(Fail::DownUnlessReady),
            ));
        }
        return Ok(ApplySummary {
            skipped,
            ready: false,
        });
    }
    let mut late: Vec<&PlanItem> = beside.into_iter().chain(deletes).collect();
    // Leases may have appeared while the new containers were starting.
    if !o.force_leases {
        let fresh = late_leases().await?;
        late.retain(|i| {
            let n = fresh.get(&i.name).copied().unwrap_or(0);
            if n > 0 {
                skipped = true;
                tell(step(
                    i,
                    &i.host,
                    StepOutcome::Skipped(Skip::LateLeases { n }),
                ));
            }
            n == 0
        });
    }
    if !late.is_empty() {
        // what is neither started nor left alone here, and runs or should
        let kept = file.deployments.iter().filter(|d| {
            let changes = |i: &PlanItem| {
                i.name == d.name && !matches!(i.action, Action::Keep | Action::Delete)
            };
            let runs = live.iter().any(|l| {
                l.deployment == d.name
                    && l.host == d.placement.host
                    && l.state == ContainerState::Running
                    && l.is_ours(fleet)
            });
            !o.proceed_without.contains(&d.name)
                && !plan.items.iter().any(changes)
                && (runs || d.policy.kind == PolicyKind::AlwaysOn)
        });
        let say = |d: &Deployment, state: State, why: Option<String>| {
            tell(ApplyStep {
                name: d.name.clone(),
                host: d.placement.host.clone(),
                action: Action::Keep,
                outcome: StepOutcome::Progress { state, why },
            });
        };
        kept_ready(kept.collect(), &*ask, o.poll, deadline, say).await?;
    }
    stop_items(&late, plan, live, hosts, &mut stopped, sink).await?;
    Ok(ApplySummary {
        skipped,
        ready: true,
    })
}
