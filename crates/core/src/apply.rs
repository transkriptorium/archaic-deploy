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
    Action, Catalogue, ContainerId, ContainerState, Deployment, DeploymentName, DeploymentsFile,
    Expect, FleetFile, GpuInfo, Host, HostName, Interrupts, Live, Manager, Placed, Plan, PlanItem,
    PolicyKind, Probe, Readiness, RecipeReqs, Refused, State, Status, SystemClock, Timing, Wanted,
    check_fit, container_spec, current_from_live, derive, derive_each, evaluate, functions_told,
    own_container, place_beside, requested_mib,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type R<T> = Result<T, String>;

pub struct ApplyOpts {
    pub allow_moves: bool,
    pub force_leases: bool,
    /// What is kept or skipped and need not be ready before something is stopped.
    pub proceed_without: BTreeSet<DeploymentName>,
    /// Whose old container may stop before the new one is ready, when both cannot run side by side.
    pub stop_first: BTreeSet<DeploymentName>,
    /// Those that somebody else starts again when their container dies: a node, a server.
    pub looked_after: BTreeSet<DeploymentName>,
    pub wait: Duration,
    pub poll: Duration,
    /// Whoever sends the calls to the containers, when that is known: they change over before the old one stops, and the calls that
    /// are going on hold up nothing.
    pub handover: Option<Arc<dyn Handover>>,
}

pub trait Handover: Send + Sync {
    /// The new container of `name` is ready: from now on it gets the calls. True: the old one, `old`, has none left and is to be
    /// stopped. False: it still has some, and whoever answers stops it after the last one.
    fn hand_over<'a>(
        &'a self,
        name: &'a DeploymentName,
        old: &'a ContainerId,
    ) -> BoxFuture<'a, R<bool>>;
}

/// Why an item was left alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Skip {
    NeedsAllowMoves,
    HoldsLeases {
        n: u32,
    },
    /// The old one would have to stop first, and nobody said that it may.
    WouldInterrupt {
        why: Interrupts,
    },
    /// It would be deleted, and stays while a recipe is refused.
    Refused {
        recipes: Vec<String>,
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
            Self::WouldInterrupt { why } => {
                write!(
                    f,
                    "would be down until the new one is ready ({why}), needs --stop-first <name>"
                )
            }
            Self::Refused { recipes } => {
                write!(
                    f,
                    "stays as long as a recipe is refused ({})",
                    recipes.join(", ")
                )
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
    if (&saved.refused, &saved.waiting, &saved.without_entry)
        != (&now.refused, &now.waiting, &now.without_entry)
    {
        return Err("plan is stale: other recipes are refused, or for another reason".into());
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
    place_checked(
        &wanted,
        fleet,
        &current_from_live(&wanted, fleet, live),
        live,
    )
}

/// `derive_placed`, where a recipe that the catalogue cannot serve does not stop the others (see `derive_each`), and with the
/// functions that run (see `functions_told`). Gives the refused ones, and the functions whose entry is missing.
///
/// Only for whoever knows no more than what runs, as the command line. A function that sleeps has no container and is not seen here:
/// a control, which knows what it told its nodes, calls `functions_told` with that and `derive_each` itself.
#[allow(clippy::type_complexity)]
pub fn derive_placed_each(
    reqs: &[RecipeReqs],
    cat: &Catalogue,
    fleet: &FleetFile,
    live: &[Live],
) -> R<(DeploymentsFile, Placed, Vec<Refused>, Vec<DeploymentName>)> {
    let ours = || live.iter().filter(|l| l.is_ours(&fleet.fleet));
    let (stay, missing) = functions_told(ours().map(|l| &l.deployment), cat);
    let reqs: Vec<_> = reqs.iter().cloned().chain([stay]).collect();
    let runs = |n: &DeploymentName| {
        ours().any(|l| l.deployment == *n && l.state == ContainerState::Running)
    };
    let (wanted, refused) = derive_each(&reqs, cat, fleet, &runs).map_err(|e| e.to_string())?;
    let current = current_from_live(&wanted, fleet, live);
    let (file, placed) =
        place_checked(&wanted, fleet, &current, live).map_err(|e| Refused::beside(&refused, e))?;
    Ok((file, placed, refused, missing))
}

/// `place` (keeping `current` where it still fits), then the per-card fit and file checks
/// `derive_placed` runs: for a caller that narrows the wanted set first, as a control does. `live`: see `place_beside`.
pub fn place_checked(
    wanted: &[Wanted],
    fleet: &FleetFile,
    current: &[Deployment],
    live: &[Live],
) -> R<(DeploymentsFile, Placed)> {
    let placed = place_beside(wanted, fleet, current, live).map_err(|e| e.to_string())?;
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

/// How one of the deployments that stay stands now.
pub struct Standing<'a> {
    pub deployment: &'a Deployment,
    pub state: State,
    pub why: Option<String>,
    /// What its machine says of its container, `Missing` when it has none; `None` when the machine does not answer.
    pub container: Option<ContainerState>,
}

impl Standing<'_> {
    pub fn runs(&self) -> bool {
        self.container == Some(ContainerState::Running)
    }
}

/// Those of `file` that stay, as they are now. Ready is only what runs and answers as declared. The container is looked at first, as an answer at its port can be that of
/// another one that still holds it. Nothing is started or stopped.
pub async fn standing<'a>(
    file: &'a DeploymentsFile,
    leave: &(dyn Fn(&DeploymentName) -> bool + Send + Sync),
    hosts: &BTreeMap<HostName, Arc<dyn Host>>,
    probe: &dyn Probe,
) -> Vec<Standing<'a>> {
    let stay: Vec<&Deployment> = file
        .deployments
        .iter()
        .filter(|d| !leave(&d.name))
        .collect();
    let mut listed = BTreeMap::new();
    for h in stay.iter().map(|d| &d.placement.host) {
        if !listed.contains_key(h) {
            let l = match hosts.get(h) {
                Some(x) => x.list_managed().await.map_err(|e| format!("host {h}: {e}")),
                None => Err(format!("host {h}: not configured")),
            };
            listed.insert(h, l);
        }
    }
    let mut all = Vec::new();
    for d in stay {
        let container = match &listed[&d.placement.host] {
            Err(_) => None,
            Ok(l) => Some(
                own_container(l, d, file.fleet.as_ref())
                    .map_or(ContainerState::Missing, |c| c.state),
            ),
        };
        let (state, why) = match (container, &listed[&d.placement.host]) {
            (None, l) => (State::Pending, l.as_ref().err().cloned()),
            (Some(ContainerState::Missing), _) => {
                (State::Pending, Some("it has no container".into()))
            }
            (Some(ContainerState::Exited { code }), _) => {
                let why = format!("its container exited with code {code}");
                (State::Pending, Some(why))
            }
            (Some(ContainerState::Running), _) => {
                let seen = probe.probe(&d.placement.url(), d.service.clone()).await;
                match evaluate(&Expect::of(d), &seen) {
                    Readiness::Ready => (State::Ready, None),
                    Readiness::Loading => (State::Loading, None),
                    Readiness::Down => (State::Starting, None),
                    Readiness::Mismatch(m) => (State::Failed, Some(m)),
                }
            }
        };
        all.push(Standing {
            deployment: d,
            state,
            why,
            container,
        });
    }
    all
}

/// `pero-0 (its container exited with code 1)`.
fn not_ready(n: &DeploymentName, s: Option<&Standing>) -> String {
    let why = s.map(|s| s.why.clone().unwrap_or_else(|| state_str(s.state)));
    format!(
        "{n} ({})",
        why.unwrap_or_else(|| "it has no container".into())
    )
}

/// Waits until everything that stays is ready. An earlier apply may have started it and given up, and what is about to stop may
/// be doing its work until then. The error names those that are not.
///
/// An `on_demand` service without a running container sleeps, or crashed and starts when somebody needs it: it counts only when
/// it is among `replaced`, the names that are about to stop elsewhere. No apply starts one under a new name.
/// `lost`: why nobody brings back a dead container of that name, and so there is nothing to wait for; `None` when somebody does.
#[allow(clippy::too_many_arguments)]
pub async fn wait_standing(
    file: &DeploymentsFile,
    leave: &(dyn Fn(&DeploymentName) -> bool + Send + Sync),
    replaced: &BTreeSet<DeploymentName>,
    lost: &(dyn Fn(&DeploymentName) -> Option<&'static str> + Send + Sync),
    hosts: &BTreeMap<HostName, Arc<dyn Host>>,
    probe: &dyn Probe,
    poll: Duration,
    deadline: tokio::time::Instant,
    sink: &Sink,
) -> R<()> {
    let mut told: BTreeMap<DeploymentName, State> = BTreeMap::new();
    let mut were_dead: BTreeSet<DeploymentName> = BTreeSet::new();
    loop {
        let mut all = standing(file, leave, hosts, probe).await;
        all.retain(|s| {
            let d = s.deployment;
            let always = d.policy.kind == PolicyKind::AlwaysOn;
            always || s.runs() || replaced.contains(&d.name)
        });
        for s in &all {
            let d = s.deployment;
            if told.insert(d.name.clone(), s.state) != Some(s.state) {
                let _ = sink.send(ApplyStep {
                    name: d.name.clone(),
                    host: d.placement.host.clone(),
                    action: Action::Keep,
                    outcome: StepOutcome::Progress {
                        state: s.state,
                        why: s.why.clone(),
                    },
                });
            }
        }
        all.retain(|s| s.state != State::Ready);
        if all.is_empty() {
            return Ok(());
        }
        // one that serves something else than declared will not change its mind
        let dead = |s: &Standing| s.container.is_some() && !s.runs();
        let now_dead = all.iter().filter(|s| dead(s));
        let now_dead: BTreeSet<_> = now_dead.map(|s| s.deployment.name.clone()).collect();
        let mut never = false;
        for s in &mut all {
            never |= s.state == State::Failed;
            if let Some(more) = lost(&s.deployment.name)
                .filter(|_| dead(s) && were_dead.contains(&s.deployment.name))
            {
                never = true;
                s.why = s.why.take().map(|w| format!("{w}, {more}"));
            }
        }
        if never || tokio::time::Instant::now() >= deadline {
            let names = all.iter().map(|s| not_ready(&s.deployment.name, Some(s)));
            return Err(names.collect::<Vec<_>>().join(", "));
        }
        // twice in a row: somebody may be replacing it this moment
        were_dead = now_dead;
        tokio::time::sleep(poll).await;
    }
}

/// Starts what the plan keeps and what does not run, once, and names them. That is no change of the plan, which compares what is
/// wanted: it needs no lease count, as a dead container holds none, and no failure of it stops anything else. An `on_demand` one
/// sleeps on until somebody needs it, unless it is to take over from one of its name.
async fn start_dead(
    plan: &Plan,
    file: &DeploymentsFile,
    hosts: &BTreeMap<HostName, Arc<dyn Host>>,
    o: &ApplyOpts,
    deletes: &[&PlanItem],
    sink: &Sink,
) -> BTreeMap<DeploymentName, Option<String>> {
    let mut again = BTreeMap::new();
    for it in plan.items.iter().filter(|i| i.action == Action::Keep) {
        let Some(d) = file.deployments.iter().find(|d| d.name == it.name) else {
            continue;
        };
        let needed =
            d.policy.kind == PolicyKind::AlwaysOn || deletes.iter().any(|x| x.name == d.name);
        let Some(host) = hosts.get(&d.placement.host).filter(|_| needed) else {
            continue;
        };
        if o.looked_after.contains(&d.name) {
            continue;
        }
        // as it is now: it may have come back since the plan was made
        let now = host.list_managed().await.unwrap_or_default();
        let Some((id, code)) =
            own_container(&now, d, Some(&plan.fleet)).and_then(|c| match c.state {
                ContainerState::Exited { code } => Some((&c.id, code)),
                _ => None,
            })
        else {
            continue;
        };
        let mut failed = None;
        let mut why = format!("its container exited with code {code} and is started again");
        let r: Result<(), String> = async {
            let spec = container_spec(d, Some(&plan.fleet)).map_err(|e| e.to_string())?;
            why += &format!("; if it exits again, `docker logs {}` says why", spec.name);
            // the same look at the card as before any other start
            let gpus = host.gpus().await.map_err(|e| e.to_string())?;
            check_fit(d, &gpus).map_err(|e| e.to_string())?;
            // its old log goes only when the new one can start
            host.takes(&spec).await.map_err(|e| e.to_string())?;
            // one of an earlier version has another name, and would stay beside the new one
            if now.iter().any(|c| c.id == *id && c.name != spec.name) {
                host.stop(id).await.map_err(|e| e.to_string())?;
            }
            host.start(&spec).await.map_err(|e| e.to_string())?;
            Ok(())
        }
        .await;
        let state = match r {
            Ok(()) => {
                let _ = sink.send(step(it, &it.host, StepOutcome::Started));
                State::Starting
            }
            Err(e) => {
                // another container of its name: another apply made it, and may be starting it this moment
                let mut theirs = false;
                for _ in 0..5 {
                    let now = host.list_managed().await.unwrap_or_default();
                    let c = own_container(&now, d, Some(&plan.fleet));
                    theirs = c.is_some_and(|c| c.state == ContainerState::Running);
                    if theirs || c.is_none_or(|c| c.id == *id) {
                        break;
                    }
                    tokio::time::sleep(o.poll).await;
                }
                if theirs {
                    why = format!(
                        "its container exited with code {code}, and another apply started it again"
                    );
                    State::Starting
                } else {
                    why = format!(
                        "its container exited with code {code} and could not be started again: {e}"
                    );
                    failed = Some(e);
                    State::Failed
                }
            }
        };
        let why = Some(why);
        let _ = sink.send(step(
            it,
            &d.placement.host,
            StepOutcome::Progress { state, why },
        ));
        again.insert(d.name.clone(), failed);
    }
    again
}

/// Before the first old container stops: whether the machines take the new ones, and whether a card would have the room for them
/// without the old ones. Where a machine cannot say whose the memory is, that shows only later.
async fn check_first(
    starts: &[&PlanItem],
    first: &[&PlanItem],
    file: &DeploymentsFile,
    fleet: &str,
    hosts: &BTreeMap<HostName, Arc<dyn Host>>,
) -> R<()> {
    let of = |i: &PlanItem| file.deployments.iter().find(|d| d.name == i.name);
    let mut cards: BTreeMap<&HostName, Vec<GpuInfo>> = BTreeMap::new();
    for d in first.iter().filter_map(|i| of(i)) {
        let at = &d.placement.host;
        let host = hosts
            .get(at)
            .ok_or_else(|| format!("host {at}: not configured"))?;
        let spec = container_spec(d, Some(fleet)).map_err(|e| e.to_string())?;
        let no = |e| format!("{}: {e}; nothing was stopped", d.name);
        host.takes(&spec).await.map_err(|e| no(e.to_string()))?;
        if !cards.contains_key(at) {
            cards.insert(at, host.gpus().await.map_err(|e| no(e.to_string()))?);
        }
    }
    for (at, card) in cards
        .iter()
        .flat_map(|(h, c)| c.iter().map(move |c| (*h, c)))
    {
        let here = |d: &&Deployment| {
            (&d.placement.host, d.placement.gpu) == (at, card.index) && !d.placement.cpu_only
        };
        let coming: Vec<_> = starts.iter().filter_map(|i| of(i)).filter(here).collect();
        let going: Vec<_> = first.iter().filter_map(|i| i.container.as_ref()).collect();
        let Some(freed) = card.holders.iter().try_fold(0, |sum, h| {
            let c = h.container.as_ref()?;
            let goes = going.iter().any(|g| g.0 == *c);
            Some(sum + if goes { h.used_mib } else { 0 })
        }) else {
            continue;
        };
        let need: u64 = coming.iter().map(|d| requested_mib(d, card)).sum();
        let room = card.free_mib + freed;
        if need > room {
            let names: Vec<_> = coming.iter().map(|d| d.name.to_string()).collect();
            return Err(format!(
                "{at} GPU {}: {} need {need} MiB, and without the old containers {room} MiB are free; nothing was stopped",
                card.index,
                names.join(", ")
            ));
        }
    }
    Ok(())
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
    let waits = |i: &PlanItem| i.action == Action::Delete && !plan.refused.is_empty();
    let changing = |i: &&PlanItem| !matches!(i.action, Action::Keep | Action::Create) && !waits(i);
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
    // an old container beside the one that takes its calls over, of a change or of an earlier one
    let hands = |i: &PlanItem| {
        let stays = || file.deployments.iter().any(|d| d.name == i.name);
        o.handover.is_some()
            && match i.action {
                Action::Update => i.beside(),
                Action::Delete => stays(),
                _ => false,
            }
    };
    let mut skipped = false;
    let mut left_alone = Vec::new();
    let (mut starts, mut deletes): (Vec<&PlanItem>, Vec<&PlanItem>) = (vec![], vec![]);
    for it in plan.items.iter().filter(|i| i.action != Action::Keep) {
        let why = if it.action == Action::Delete && !plan.refused.is_empty() {
            let recipes = plan.refused.iter().map(|r| r.recipe.clone()).collect();
            Some(Skip::Refused { recipes })
        } else if matches!(it.action, Action::Move | Action::Adopt) && !o.allow_moves {
            Some(Skip::NeedsAllowMoves)
        } else if !matches!(it.action, Action::Create)
            && it.leases.unwrap_or(0) > 0
            && !o.force_leases
            // the calls go on: it is only stopped when they have ended
            && !(it.action == Action::Update && it.beside() || hands(it))
        {
            Some(Skip::HoldsLeases {
                n: it.leases.unwrap_or(0),
            })
        } else {
            let why = it.interrupts.filter(|_| !o.stop_first.contains(&it.name));
            why.map(|why| Skip::WouldInterrupt { why })
        };
        match why {
            Some(why) => {
                skipped = true;
                if it.action != Action::Delete {
                    left_alone.push(it.name.clone());
                }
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
                || f.holds(&to.host, to.port)
        }) {
            return Err(format!(
                "refused: {} on {}:{} collides with foreign container {} ({}); nothing was changed",
                it.name, to.host, to.port, f.id.0, f.deployment
            ));
        }
    }
    let tried = start_dead(plan, file, hosts, o, &deletes, sink).await;
    let started_again: BTreeSet<DeploymentName> = tried.keys().cloned().collect();
    // the real reason, behind how its old container ended
    let and_why = |mut e: String| {
        for (n, w) in tried.iter().filter(|(n, _)| !o.proceed_without.contains(n)) {
            if let Some(w) = w {
                e += &format!("; {n} could not be started again: {w}");
            }
        }
        e
    };
    // A move to another machine, and a change that both fit for, start beside the old container. Else the old one goes first.
    let (beside, first): (Vec<&PlanItem>, Vec<&PlanItem>) = starts
        .iter()
        .copied()
        .filter(|i| i.action != Action::Create)
        .partition(|i| i.beside());
    if !first.is_empty() {
        check_first(&starts, &first, file, fleet, hosts).await?;
    }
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
        // the old one may still run beside it: that is not the one to take over
        m.set_adopt_by_hash(true);
        m.set_beside(true);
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
            let n = match hands(i) {
                true => 0,
                false => fresh.get(&i.name).copied().unwrap_or(0),
            };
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
    let past = |n: &DeploymentName| o.proceed_without.contains(n);
    // Who takes over from what is deleted, nobody knows. A move is its own successor: it is looked at once more right before
    // its source goes, as its new container may have died since it was ready.
    let (moved, deleted): (Vec<_>, Vec<_>) =
        late.into_iter().partition(|i| i.action != Action::Delete);
    let may_stop = async |it: &PlanItem| -> R<bool> {
        match (&o.handover, victim(live, it)) {
            (Some(h), Some(l)) if hands(it) => h.hand_over(&it.name, &l.id).await,
            _ => Ok(true),
        }
    };
    let mut dead = Vec::new();
    for it in moved.into_iter().filter(|i| victim(live, i).is_some()) {
        let others = |n: &DeploymentName| *n != it.name;
        // one answer can be slow, and with its source left here the next plan sees a deletion
        let mut now = standing(file, &others, hosts, &*ask).await;
        for _ in 0..4 {
            if past(&it.name) || !now.iter().any(|s| s.runs() && s.state != State::Ready) {
                break;
            }
            tokio::time::sleep(o.poll).await;
            now = standing(file, &others, hosts, &*ask).await;
        }
        let ready = now.iter().any(|s| s.state == State::Ready);
        if ready && !may_stop(it).await? {
            continue;
        }
        if past(&it.name) || ready {
            stop_items(&[it], plan, live, hosts, &mut stopped, sink).await?;
        } else {
            dead.push(not_ready(&it.name, now.first()));
        }
    }
    if !dead.is_empty() {
        return Err(format!(
            "nothing more was stopped: started beside and not ready any more, so what it replaces keeps running: {}",
            dead.join(", ")
        ));
    }
    if deleted.iter().any(|i| victim(live, i).is_some()) {
        let left: Vec<&str> = left_alone
            .iter()
            .filter(|n| !past(n))
            .map(|n| n.as_ref() as &str)
            .collect();
        if !left.is_empty() {
            return Err(format!(
                "nothing more was stopped: skipped, and may be what replaces it: {}",
                left.join(", ")
            ));
        }
        // what was started just now among them: it is looked at again
        let lost = |n: &DeploymentName| {
            (!o.looked_after.contains(n)).then_some("and nobody starts it again")
        };
        let replaced = deleted.iter().map(|i| i.name.clone()).collect();
        wait_standing(
            file, &past, &replaced, &lost, hosts, &*ask, o.poll, deadline, sink,
        )
        .await
        .map_err(|e| and_why(format!("nothing more was stopped: kept and not ready: {e}")))?;
    }
    let mut gone = Vec::new();
    for it in deleted {
        match may_stop(it).await? {
            true => gone.push(it),
            // nothing is left to be done for it here
            false => tell(step(it, &it.host, StepOutcome::Stopped)),
        }
    }
    stop_items(&gone, plan, live, hosts, &mut stopped, sink).await?;
    if !started_again.is_empty() {
        let leave = |n: &DeploymentName| past(n) || !started_again.contains(n);
        let lost = |_: &DeploymentName| Some("and nobody starts it again");
        let probe = &*ask;
        wait_standing(
            file,
            &leave,
            &started_again,
            &lost,
            hosts,
            probe,
            o.poll,
            deadline,
            sink,
        )
        .await
        .map_err(|e| and_why(format!("started again and not ready: {e}")))?;
    }
    Ok(ApplySummary {
        skipped,
        ready: true,
    })
}
