//! The node's own `Manager` over its `PolicyHost`, the desired set it keeps in
//! `desired.json`, and the control's two apply phases run from local state.
//!
//! The Manager runs whether or not the control is reachable: it restarts a
//! crashed service per its policy, and an idle-stop waits for the leases the
//! control last sent. Plans arrive only through `desired`, which the node
//! router serves inside the paired tunnel; the fleet, live and foreign sets
//! come from `control.json` and the local runtime, never from the wire.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use archaic_deploy_catalogue::Store;
use archaic_deploy_core::{
    Action, ApplyOpts, ApplyStep, BoxFuture, Clock, ContainerId, ContainerSpec, ContainerState,
    Deployment, DeploymentName, DeploymentsFile, Fail, Handover, Host, HostError, HostName,
    HostSpec, LABEL_SPEC_HASH, Lease, Live, ManagedContainer, Manager, ManagerError, Plan,
    PlanItem, Probe, Skip, State, Status, StepOutcome, Timing, apply_items, container_spec,
    hash_of, wait_standing,
};
use archaic_deploy_fleet::wire::{ApplyEvent, Leases, NodeApply, NodeEvent, Phase};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedMutexGuard, broadcast};

use crate::drain::Drain;
use crate::owned::{AtItsAddress, is_owned};
use crate::policy::PolicyHost;
use crate::state::{write_apart, write_private};

pub const DESIRED_FILE: &str = "desired.json";
/// Leases held per deployment at most; only zero or not matters to idle-stop.
const MAX_LEASES: u32 = 1024;

/// The last accepted desired set: the plan whose phase set it, and the
/// deployments this node runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Desired {
    pub plan_id: Option<String>,
    pub deployments: Vec<Deployment>,
}

/// Why `PUT /node/v1/desired` was not taken.
#[derive(Debug)]
pub enum Refusal {
    /// Another phase is still running.
    Busy,
    /// Nothing was changed.
    Refused(String),
}

/// Whatever becomes of the caller, this goes on to its end. A panic in it is the caller's.
async fn through<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    match tokio::spawn(work).await {
        Ok(done) => done,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}

/// Why a service was not forgotten; nothing was changed.
#[derive(Debug)]
pub enum Kept {
    /// A phase runs.
    Busy,
    /// This node was not told to run it.
    Unknown,
    /// It has this container.
    Has(ContainerId),
    /// The runtime didn't say what there is.
    Host(HostError),
    /// `desired.json` could not be written.
    NotWritten(String),
}

type CheckAll = dyn Fn(&[ContainerSpec]) -> Result<(), String> + Send + Sync;

pub struct Node {
    host: Arc<dyn Host>,
    check_all: Box<CheckAll>,
    m: Arc<Manager>,
    me: HostName,
    fleet: String,
    dir: PathBuf,
    probe: Arc<dyn Probe>,
    clock: Arc<dyn Clock>,
    /// Held while a phase runs: a second phase, start and stop get 409.
    phase: Arc<tokio::sync::Mutex<()>>,
    /// The phase only waits, and changes nothing yet: a service can be started and stopped meanwhile.
    waits: AtomicBool,
    /// Held by each reconcile pass, a phase's changes, start and stop: they wait for each other.
    busy: Arc<tokio::sync::Mutex<()>>,
    desired: Mutex<Desired>,
    leases: Mutex<Vec<Lease>>,
    events: broadcast::Sender<NodeEvent>,
    wait: Duration,
    poll: Duration,
    pull_timeout: Duration,
    /// The calls that go through this node, and the old containers that end theirs.
    pub(crate) drain: Arc<Drain>,
    /// The models on this machine, when it takes any.
    weights: Option<Arc<Store>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The calls of a phase's deployments change over to their new containers.
struct Switch {
    node: Arc<Node>,
    given: Vec<Deployment>,
    /// Those that have.
    done: Mutex<BTreeSet<DeploymentName>>,
    /// The old ones without calls, with their content. The phase stops them.
    closed: Mutex<Vec<(DeploymentName, ContainerId, Option<String>)>>,
}

/// How often a plan looks whether an old container that is just being stopped is gone: with two seconds in between, three minutes. A
/// stop ends, well or not, within the two that Docker's answer may take.
const BEING_STOPPED: u32 = 90;

fn not_stopped(id: &ContainerId, wait: u64, e: &str) -> String {
    format!(
        "{0}: this old container was not stopped and runs on; tried again in {wait} s ({e}). If that does not end, `docker rm -f {0}` on \
         this machine removes it",
        id.0
    )
}

impl Handover for Switch {
    fn hand_over<'a>(
        &'a self,
        name: &'a DeploymentName,
        old: &'a ContainerId,
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let (n, d) = (&self.node, self.given.iter().find(|d| d.name == *name));
            let d = d.ok_or_else(|| format!("{name} does not stay"))?;
            let hash = hash_of(d).map_err(|e| e.to_string())?;
            let all = n.host.list_managed().await.map_err(|e| e.to_string())?;
            let of = |c: &ManagedContainer| c.labels.get(LABEL_SPEC_HASH).cloned();
            let new = all.iter().find(|c| {
                c.deployment == *name
                    && c.id != *old
                    && c.state == ContainerState::Running
                    && is_owned(c, &n.fleet)
                    && of(c).as_ref() == Some(&hash)
            });
            // a dead twin of the one that runs has nothing to hand over
            let Some(new) = new else {
                return Ok(true);
            };
            let was = all.iter().find(|c| c.id == *old).and_then(of);
            // in this order: on the list while the calls still go to it, it could be closed under them
            n.m.take_over(d.clone(), new);
            n.drain.add(name, old, was.clone(), n.clock.now());
            lock(&self.done).insert(name.clone());
            let idle = n.drain.close_if_idle(old);
            if idle {
                n.drain.forget(old);
                lock(&self.closed).push((name.clone(), old.clone(), was));
            }
            n.drain.write().await;
            Ok(idle)
        })
    }
}

impl Node {
    /// Reads `desired.json` from `dir` and adopts what of it already runs,
    /// restarting nothing. `fleet` comes from `control.json`.
    #[allow(clippy::too_many_arguments)]
    pub async fn load<H: Host + 'static>(
        host: Arc<PolicyHost<H>>,
        me: HostName,
        fleet: String,
        dir: PathBuf,
        probe: Arc<dyn Probe>,
        clock: Arc<dyn Clock>,
        timing: Timing,
        poll: Duration,
        pull_timeout: Duration,
        drain_for: Duration,
    ) -> Node {
        let desired = match std::fs::read(dir.join(DESIRED_FILE)) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                eprintln!("{DESIRED_FILE}: {e}; starting with nothing desired");
                Desired::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Desired::default(),
            Err(e) => {
                eprintln!("{DESIRED_FILE}: {e}; starting with nothing desired");
                Desired::default()
            }
        };
        let check = host.clone();
        let host: Arc<dyn Host> = host;
        let probe: Arc<dyn Probe> = Arc::new(AtItsAddress {
            inner: probe,
            host: host.clone(),
            fleet: fleet.clone(),
        });
        let wait = Duration::from_secs(timing.start_timeout_secs);
        let m = Arc::new(Manager::new(
            [(me.clone(), host.clone())].into(),
            [(me.clone(), HostSpec::Local)].into(),
            probe.clone(),
            clock.clone(),
            timing,
        ));
        m.set_fleet(Some(fleet.clone()));
        m.set_adopt_by_hash(true);
        let wanted = desired.deployments.iter().filter_map(|d| hash_of(d).ok());
        let drain = Drain::load(dir.clone(), drain_for.as_secs(), &wanted.collect());
        let node = Node {
            drain,
            host,
            check_all: Box::new(move |s| check.check_all(s)),
            m,
            me,
            fleet,
            dir,
            probe,
            clock,
            phase: Arc::default(),
            waits: AtomicBool::new(false),
            busy: Arc::default(),
            desired: Mutex::new(desired.clone()),
            leases: Mutex::default(),
            events: broadcast::channel(1024).0,
            wait,
            poll,
            pull_timeout,
            weights: None,
        };
        if let Err(e) = node.m.adopt(&node.file(desired.deployments)).await {
            eprintln!("adopt {DESIRED_FILE}: {e}");
        }
        node
    }

    fn file(&self, deployments: Vec<Deployment>) -> DeploymentsFile {
        DeploymentsFile {
            fleet: Some(self.fleet.clone()),
            hosts: [(self.me.clone(), HostSpec::Local)].into(),
            deployments,
        }
    }

    pub fn with_weights(mut self, s: Option<Arc<Store>>) -> Node {
        self.weights = s;
        self
    }

    pub(crate) fn weights(&self) -> Option<&Arc<Store>> {
        self.weights.as_ref()
    }

    /// The models that the desired deployments mount.
    pub(crate) fn wanted_models(&self) -> BTreeSet<String> {
        let Some(s) = &self.weights else {
            return BTreeSet::new();
        };
        let d = lock(&self.desired).deployments.clone();
        let specs = d.iter().filter_map(|d| container_spec(d, None).ok());
        specs
            .flat_map(|s| s.mounts)
            .filter_map(|m| s.digest_at(Path::new(&m.host_path)))
            .collect()
    }

    /// Whatever a container mounts from the models' folder is one whole model. Those it names are in use from now on.
    fn check_models(&self, specs: &[ContainerSpec]) -> Result<(), String> {
        let Some(s) = &self.weights else {
            return Ok(());
        };
        for (spec, m) in specs
            .iter()
            .flat_map(|s| s.mounts.iter().map(move |m| (s, m)))
        {
            let path = Path::new(&m.host_path);
            // a link may lead there by another name
            let real = path.canonicalize().unwrap_or_else(|_| path.into());
            if !real.starts_with(s.root()) && !path.starts_with(s.root()) {
                continue;
            }
            let digest = s.digest_at(path).ok_or_else(|| {
                format!(
                    "{}: {} is in the models' folder and is no model",
                    spec.name, m.host_path
                )
            })?;
            let here = s.claim(&digest, self.clock.now());
            if !here.map_err(|e| e.to_string())? {
                return Err(format!(
                    "{}: its model {digest} is not on this machine",
                    spec.name
                ));
            }
        }
        Ok(())
    }

    pub fn manager(&self) -> &Arc<Manager> {
        &self.m
    }

    pub fn host(&self) -> &Arc<dyn Host> {
        &self.host
    }

    pub fn fleet(&self) -> &str {
        &self.fleet
    }

    pub fn now(&self) -> u64 {
        self.clock.now()
    }

    pub fn desired_plan(&self) -> Option<String> {
        lock(&self.desired).plan_id.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NodeEvent> {
        self.events.subscribe()
    }

    /// Starts a service because the control asks. `None` while something else is being changed. Once begun it goes through to its end in a task of its own: a caller who
    /// hangs up would leave a container that was made and never runs.
    pub async fn start(
        self: &Arc<Self>,
        name: &DeploymentName,
    ) -> Option<Result<Status, ManagerError>> {
        let (node, name) = (self.clone(), name.clone());
        through(async move {
            let _g = node.hold_one().await?;
            Some(node.m.start(&name).await)
        })
        .await
    }

    /// Stops it for good, as `start` in a task of its own: else a caller who hangs up would leave a container that runs and is taken for stopped, so that nobody
    /// starts it again after a crash.
    pub async fn stop(
        self: &Arc<Self>,
        name: &DeploymentName,
    ) -> Option<Result<Status, ManagerError>> {
        let (node, name) = (self.clone(), name.clone());
        through(async move {
            let _g = node.hold_one().await?;
            Some(node.m.stop(&name).await)
        })
        .await
    }

    /// Forgets a service that has no container here, as when it rested or never got one: no plan can stop it, and until then it keeps its port. The runtime is
    /// asked now, and nothing here ever stops a container. In a task of its own: a caller who leaves in the middle must not leave it half forgotten.
    pub async fn forget(self: &Arc<Self>, name: &DeploymentName) -> Result<(), Kept> {
        let (node, name) = (self.clone(), name.clone());
        through(async move { node.forget_now(&name).await }).await
    }

    async fn forget_now(&self, name: &DeploymentName) -> Result<(), Kept> {
        let _g = self.hold().await.ok_or(Kept::Busy)?;
        let mut d = lock(&self.desired).clone();
        d.deployments.retain(|d| d.name != *name);
        if d.deployments.len() == lock(&self.desired).deployments.len() {
            return Err(Kept::Unknown);
        }
        let all = self.host.list_managed().await.map_err(Kept::Host)?;
        let its = |c: &&ManagedContainer| c.deployment == *name && is_owned(c, &self.fleet);
        if let Some(c) = all.iter().find(its) {
            return Err(Kept::Has(c.id.clone()));
        }
        // the file first: what it still has comes back with the next start, and its port may have another service by then
        let bytes = serde_json::to_vec_pretty(&d).expect("desired serialises");
        let dir = self.dir.clone();
        let write = move || write_private(&dir, DESIRED_FILE, &bytes);
        let written = tokio::task::spawn_blocking(write).await;
        let written = written.unwrap_or_else(|e| Err(e.to_string()));
        written.map_err(Kept::NotWritten)?;
        *lock(&self.desired) = d.clone();
        if let Err(e) = self.m.adopt(&self.file(d.deployments)).await {
            eprintln!("adopt: {e}");
        }
        Ok(())
    }

    /// One reconcile pass, never during a phase.
    pub async fn tick(&self) {
        let _g = self.busy.lock().await;
        self.m.reconcile().await;
    }

    /// Stops the old containers that have ended their calls, or whose time is up. Also during a phase, which can last long.
    pub async fn end_old_ones(&self) {
        // while the new one can't take calls, the old one does
        let needed = |n: &DeploymentName| {
            self.m.status(n).is_some_and(|s| {
                !s.held && matches!(s.state, State::Starting | State::Loading | State::Failed)
            })
        };
        for id in self.drain.due(self.clock.now(), &needed) {
            match self.host.stop(&id).await {
                Ok(()) => {
                    self.drain.forget(&id);
                    self.drain.write().await;
                }
                Err(e) => {
                    let wait = self.drain.not_stopped(&id, self.clock.now());
                    eprintln!("{}", not_stopped(&id, wait, &e.to_string()));
                }
            }
        }
    }

    /// Nothing changes but by the caller: `None` while a phase runs; otherwise both
    /// locks, after waiting out a reconcile pass in progress.
    pub async fn hold(
        &self,
    ) -> Option<(
        tokio::sync::MutexGuard<'_, ()>,
        tokio::sync::MutexGuard<'_, ()>,
    )> {
        let phase = self.phase.try_lock().ok()?;
        Some((phase, self.busy.lock().await))
    }

    /// As `hold`, for the start and stop of one service, which also a phase that still waits lets through.
    pub async fn hold_one(
        &self,
    ) -> Option<(
        Option<tokio::sync::MutexGuard<'_, ()>>,
        tokio::sync::MutexGuard<'_, ()>,
    )> {
        if let Some((phase, busy)) = self.hold().await {
            return Some((Some(phase), busy));
        }
        if !self.waits.load(Ordering::SeqCst) {
            return None;
        }
        let busy = self.busy.lock().await;
        // the phase may have gone on in the meantime; from here it waits for this lock
        self.waits.load(Ordering::SeqCst).then_some((None, busy))
    }

    /// Holds exactly the control's counts as Manager leases; the new ones are
    /// taken before the old ones go, so idle-stop never sees a gap.
    pub fn set_leases(&self, l: &Leases) {
        let mut fresh = vec![];
        for (name, n) in &l.0 {
            if self.m.status(name).is_some() {
                fresh.extend((0..(*n).min(MAX_LEASES)).map(|_| self.m.lease(name)));
            }
        }
        *lock(&self.leases) = fresh;
    }

    /// The control is gone: its leases go with it.
    pub fn drop_leases(&self) {
        lock(&self.leases).clear();
    }

    /// Takes one phase of a plan: checks it whole against local state and the
    /// policy, then runs it in the background, its steps going out as `apply`
    /// events. A refusal changes nothing and calls no runtime method that acts.
    pub async fn desired(self: &Arc<Self>, a: NodeApply) -> Result<(), Refusal> {
        let guard = self
            .phase
            .clone()
            .try_lock_owned()
            .map_err(|_| Refusal::Busy)?;
        let refuse = |m: String| Refusal::Refused(m);
        let mut names = BTreeSet::new();
        for d in &a.deployments {
            if d.placement.host != self.me {
                return Err(refuse(format!(
                    "{} is placed on {}",
                    d.name, d.placement.host
                )));
            }
            if !names.insert(&d.name) {
                return Err(refuse(format!("{} is listed twice", d.name)));
            }
        }
        let listed = self
            .host
            .list_managed()
            .await
            .map_err(|e| refuse(e.to_string()))?;
        let (mine, other): (Vec<_>, Vec<_>) = listed.iter().partition(|c| is_owned(c, &self.fleet));
        let live: Vec<Live> = mine
            .iter()
            .map(|c| Live::from_managed(self.me.clone(), c))
            .collect();
        let foreign = other
            .iter()
            .map(|c| Live::from_managed(self.me.clone(), c))
            .collect();
        let mut items = Vec::with_capacity(a.items.len());
        for it in &a.items {
            items.push(
                self.local_item(a.phase, it, &names, &a.deployments, &live)
                    .map_err(refuse)?,
            );
        }
        // The last of the checks may make writable dirs, and removes them on refusal.
        let specs = a
            .deployments
            .iter()
            .map(|d| container_spec(d, Some(&self.fleet)).map_err(|e| refuse(e.to_string())))
            .collect::<Result<Vec<_>, _>>()?;
        self.check_models(&specs).map_err(refuse)?;
        (self.check_all)(&specs).map_err(refuse)?;
        let plan = Plan {
            fleet: self.fleet.clone(),
            items,
            budgets: vec![],
            foreign,
            refused: vec![],
            waiting: vec![],
            without_entry: vec![],
            warnings: vec![],
            derived_hash: String::new(),
            live_hash: String::new(),
        };
        let node = self.clone();
        tokio::spawn(async move { node.run_phase(a, plan, live, guard).await });
        Ok(())
    }

    /// The item as this node runs it, or why it is refused. A stop may only
    /// name a container of this fleet listed here; a move's source on another
    /// node is not this node's to stop.
    fn local_item(
        &self,
        phase: Phase,
        it: &PlanItem,
        names: &BTreeSet<&DeploymentName>,
        stay: &[Deployment],
        live: &[Live],
    ) -> Result<PlanItem, String> {
        let mut it = it.clone();
        let from_here = it.from.as_ref().is_none_or(|f| f.host == self.me);
        let ok = match (phase, it.action) {
            (_, Action::Keep) => return Ok(it),
            (Phase::Start, Action::Create | Action::Update | Action::Adopt | Action::Move) => {
                if !from_here {
                    it.container = None;
                }
                it.host == self.me
                    && it.to.as_ref().is_some_and(|t| t.host == self.me)
                    && names.contains(&it.name)
            }
            (Phase::Stop, Action::Delete) => {
                it.host == self.me
                    && stay
                        .iter()
                        .all(|d| d.name != it.name || beside_its_own(d, &it, live))
            }
            // A move's source: stopped here once its target elsewhere is ready.
            (Phase::Stop, Action::Move) if from_here && it.host != self.me => {
                it.host = self.me.clone();
                it.from = None;
                it.to = None;
                it.action = Action::Delete;
                !names.contains(&it.name)
            }
            _ => false,
        };
        if !ok {
            return Err(format!(
                "{} {:?} on {} does not belong in phase {phase:?} on this node",
                it.name, it.action, it.host
            ));
        }
        if let Some(id) = &it.container
            && !live.iter().any(|l| l.id == *id)
        {
            return Err(format!(
                "{}: container {} is not one of this node's",
                it.name, id.0
            ));
        }
        if it.action == Action::Delete && it.container.is_none() {
            return Err(format!("{}: a stop names no container", it.name));
        }
        Ok(it)
    }

    /// Waits until everything that stays is ready, and holds the node still then. Reconcile goes on meanwhile, so what has just
    /// crashed comes back, and a service can be woken.
    async fn hold_when_ready(
        &self,
        given: &DeploymentsFile,
        past: &BTreeSet<DeploymentName>,
        hosts: &BTreeMap<HostName, Arc<dyn Host>>,
    ) -> Result<OwnedMutexGuard<()>, String> {
        // The steps of what is kept are not the control's.
        let (quiet, _) = tokio::sync::mpsc::unbounded_channel();
        let leave = |n: &DeploymentName| past.contains(n);
        let lost = |n: &DeploymentName| {
            let held = self.m.status(n).is_some_and(|s| s.held);
            held.then_some("stopped by someone")
        };
        // a name that stops here stays on another machine, if at all
        let none = BTreeSet::new();
        let probe = &*self.probe;
        let ready = |until| {
            wait_standing(
                given, &leave, &none, &lost, hosts, probe, self.poll, until, &quiet,
            )
        };
        let until = tokio::time::Instant::now() + self.wait;
        loop {
            self.waits.store(true, Ordering::SeqCst);
            let r = ready(until).await;
            self.waits.store(false, Ordering::SeqCst);
            r.map_err(|e| format!("nothing more was stopped: kept and not ready: {e}"))?;
            let busy = self.busy.clone().lock_owned().await;
            // looked at once more with the node held still; whoever died meanwhile can only come back when it is let go
            let now = tokio::time::Instant::now();
            if now >= until || ready(now).await.is_ok() {
                return Ok(busy);
            }
            drop(busy);
            tokio::time::sleep(self.poll).await;
        }
    }

    /// What takes the place of a container that stops first is written down before it does. A node that is started again in the
    /// middle goes on with the new one, and does not bring the old one back beside it. The phase writes the list anew at its end.
    async fn before_the_stop(&self, a: &NodeApply, items: &[PlanItem]) {
        let mut d = lock(&self.desired).clone();
        let mut any = false;
        for i in items
            .iter()
            .filter(|i| i.container.is_some() && !i.beside())
        {
            let skipped = i.leases.unwrap_or(0) > 0 && !a.force_leases
                || i.action != Action::Update && !a.allow_moves;
            if skipped {
                continue;
            }
            let new = a.deployments.iter().find(|n| n.name == i.name);
            let old = d.deployments.iter_mut().find(|o| o.name == i.name);
            if let (Some(new), Some(old)) = (new, old) {
                *old = new.clone();
                any = true;
            }
        }
        if any {
            self.write(&d).await;
        }
    }

    async fn write(&self, d: &Desired) {
        let bytes = serde_json::to_vec_pretty(d).expect("desired serialises");
        write_apart(&self.dir, DESIRED_FILE, bytes).await;
    }

    async fn run_phase(
        self: Arc<Self>,
        a: NodeApply,
        plan: Plan,
        live: Vec<Live>,
        _phase: OwnedMutexGuard<()>,
    ) {
        let tell = {
            let (events, clock, plan_id, phase) = (
                self.events.clone(),
                self.clock.clone(),
                a.plan_id.clone(),
                a.phase,
            );
            move |step: ApplyStep| {
                let _ = events.send(NodeEvent::Apply(ApplyEvent {
                    plan_id: plan_id.clone(),
                    phase,
                    step,
                    at: clock.now(),
                }));
            }
        };
        let changing: Vec<_> = plan
            .items
            .iter()
            .filter(|i| i.action != Action::Keep)
            .collect();
        let not_started = |why: &str, skip: &BTreeSet<DeploymentName>| {
            for it in changing.iter().filter(|i| !skip.contains(&i.name)) {
                let outcome = StepOutcome::Failed(Fail::NotStarted(why.to_string()));
                tell(ApplyStep {
                    name: it.name.clone(),
                    host: it.host.clone(),
                    action: original(&a, it),
                    outcome,
                });
            }
        };
        // Every image is here before anything stops.
        let images: BTreeSet<&str> = a
            .deployments
            .iter()
            .filter(|d| changing.iter().any(|i| i.name == d.name))
            .map(|d| d.image.as_ref() as &str)
            .collect();
        for img in images {
            // Reconcile goes on meanwhile: a stalled registry never pauses crash-restart.
            let why = match tokio::time::timeout(self.pull_timeout, self.host.pull(img)).await {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => format!("pull {img}: {e}"),
                Err(_) => format!("pull {img}: no answer in {:?}", self.pull_timeout),
            };
            not_started(&why, &BTreeSet::new());
            return;
        }
        let hosts = [(self.me.clone(), self.host.clone())].into();
        let given = self.file(a.deployments.clone());
        // One that was ending its calls is wanted again: it stays. One that is being stopped is gone in a moment, and made anew.
        let wanted: BTreeSet<String> = a
            .deployments
            .iter()
            .filter_map(|d| hash_of(d).ok())
            .collect();
        let ending = !self.drain.standing().is_empty();
        let mut looks = 0;
        while !self.drain.keep(&wanted) {
            looks += 1;
            if looks > BEING_STOPPED {
                let why = format!(
                    "a container that this plan would keep is being stopped, and Docker on {} does not get that done. `docker ps` there \
                     shows it, `docker rm -f` removes it; then plan again",
                    self.me
                );
                not_started(&why, &BTreeSet::new());
                return;
            }
            tokio::time::sleep(self.poll).await;
        }
        if ending {
            self.drain.write().await;
        }
        let switch = Arc::new(Switch {
            node: self.clone(),
            given: a.deployments.clone(),
            done: Mutex::default(),
            closed: Mutex::default(),
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ApplyStep>();
        let forward = {
            let (tell, a) = (tell.clone(), a.clone());
            tokio::spawn(async move {
                let (mut touched, mut started, mut stopped) =
                    (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
                let mut late = BTreeSet::new();
                while let Some(mut s) = rx.recv().await {
                    match &s.outcome {
                        StepOutcome::Skipped(Skip::LateLeases { .. }) => {
                            late.insert(s.name.clone());
                        }
                        StepOutcome::Skipped(_) | StepOutcome::Failed(Fail::NotStarted(_)) => {}
                        o => {
                            touched.insert(s.name.clone());
                            if *o == StepOutcome::Started {
                                started.insert(s.name.clone());
                            }
                            if *o == StepOutcome::Stopped {
                                stopped.insert(s.name.clone());
                            }
                        }
                    }
                    if a.items.iter().any(|i| i.name == s.name) {
                        s.action = action_of(&a, &s.name, s.action);
                    }
                    tell(s);
                }
                (touched, started, stopped, late)
            })
        };
        let m = self.m.clone();
        let late = move || -> BoxFuture<'static, Result<BTreeMap<DeploymentName, u32>, String>> {
            let held = m
                .statuses()
                .into_iter()
                .map(|s| (s.name, s.leases))
                .collect();
            Box::pin(async move { Ok(held) })
        };
        // A move's source runs here as a delete. The control saw its target ready, so nothing here is asked; who takes over from
        // what is deleted, nobody knows.
        let everything: BTreeSet<DeploymentName> =
            a.deployments.iter().map(|d| d.name.clone()).collect();
        let moves = |i: &&PlanItem| original(&a, i) == Action::Move;
        let (moved, rest): (Vec<_>, Vec<_>) = match a.phase {
            Phase::Start => (vec![], plan.items.clone()),
            Phase::Stop => {
                let (m, r): (Vec<_>, Vec<_>) = plan.items.iter().partition(moves);
                (
                    m.into_iter().cloned().collect(),
                    r.into_iter().cloned().collect(),
                )
            }
        };
        let of = |items| Plan {
            items,
            ..plan.clone()
        };
        let run = async |plan: Plan, past: &BTreeSet<DeploymentName>, wait: Duration| {
            let opts = ApplyOpts {
                allow_moves: a.allow_moves,
                force_leases: a.force_leases,
                proceed_without: past.clone(),
                // the control asked for it
                stop_first: everything.clone(),
                // this node's own Manager does
                looked_after: everything.clone(),
                wait,
                poll: self.poll,
                handover: Some(switch.clone()),
            };
            let probe = self.probe.clone();
            apply_items(&plan, &given, &live, &hosts, probe, &opts, &late, &tx).await
        };
        // From where a lock on `busy` is held the phase changes containers: no reconcile pass runs beside it.
        let mut res = Ok(());
        if !moved.is_empty() {
            let _busy = self.busy.lock().await;
            res = run(of(moved), &everything, self.wait).await.map(drop);
        }
        let mut wait = self.wait;
        let mut still = None;
        if a.phase == Phase::Stop && !rest.is_empty() && res.is_ok() {
            match self
                .hold_when_ready(&given, &a.proceed_without, &hosts)
                .await
            {
                Ok(busy) => still = Some(busy),
                Err(e) => res = Err(e),
            }
            // looked at once more, with the node held still: some tries, as one answer can be slow, and no long wait
            wait = self.poll * 5;
        }
        let _busy = match still {
            Some(busy) => busy,
            None => self.busy.clone().lock_owned().await,
        };
        if a.phase == Phase::Start {
            self.before_the_stop(&a, &rest).await;
        }
        if res.is_ok() && !rest.is_empty() {
            res = run(of(rest), &a.proceed_without, wait).await.map(drop);
        }
        drop(tx);
        let (touched, started, stopped, late) = forward.await.unwrap_or_default();
        if let Err(e) = &res {
            eprintln!("plan {} phase {:?}: {e}", a.plan_id, a.phase);
            not_started(e, &touched);
        }
        let switched = lock(&switch.done).clone();
        // An item left alone keeps what it had; one that changed takes the new
        // declaration; a stopped one without a new declaration is forgotten.
        let untouched: BTreeSet<_> = changing
            .iter()
            .map(|i| &i.name)
            .filter(|n| !touched.contains(*n))
            .collect();
        // An old one that still runs does the work until the new one has taken over. So its declaration stays, and calls go to it.
        // One that is only left for its last calls does not count.
        let now = self.host.list_managed().await;
        // Docker can refuse to stop a container, and then it runs on. When nobody knows, a stop too many does no harm.
        let closed = std::mem::take(&mut *lock(&switch.closed));
        let mut left = false;
        for (name, id, hash) in closed {
            let there = |all: &Vec<ManagedContainer>| all.iter().any(|c| c.id == id);
            if now.as_ref().map_or(true, there) {
                let wait = self.drain.runs_on(&name, &id, hash, self.clock.now());
                eprintln!("{}", not_stopped(&id, wait, "see the plan"));
                left = true;
            }
        }
        if left {
            self.drain.write().await;
        }
        let now = now.unwrap_or_default();
        let runs = |d: &Deployment| {
            let hash = hash_of(d).ok();
            now.iter().any(|c| {
                c.deployment == d.name
                    && is_owned(c, &self.fleet)
                    && c.state == ContainerState::Running
                    && c.labels.get(LABEL_SPEC_HASH) == hash.as_ref()
            })
        };
        let before = lock(&self.desired).deployments.clone();
        let goes_on = |new: &Deployment| {
            before.iter().any(|old| {
                old.name == new.name
                    && hash_of(old).ok() != hash_of(new).ok()
                    && !late.contains(&old.name)
                    && !switched.contains(&old.name)
                    && runs(old)
            })
        };
        for d in a.deployments.iter().filter(|d| goes_on(d) && runs(d)) {
            let Some(it) = a.items.iter().find(|i| i.name == d.name) else {
                continue;
            };
            let name = container_spec(d, None).map(|s| s.name).unwrap_or_default();
            tell(ApplyStep {
                name: d.name.clone(),
                host: self.me.clone(),
                action: it.action,
                outcome: StepOutcome::Progress {
                    state: State::Loading,
                    why: Some(format!(
                        "the new container did not take over and still holds its memory; the old one goes on. On {}: `docker logs \
                         {name}` shows why, `docker rm -f {name}` removes it",
                        self.me
                    )),
                },
            });
        }
        let mut next: BTreeMap<DeploymentName, Deployment> = lock(&self.desired)
            .deployments
            .iter()
            .filter(|d| !stopped.contains(&d.name))
            .map(|d| (d.name.clone(), d.clone()))
            .collect();
        for d in a
            .deployments
            .iter()
            .filter(|d| !untouched.contains(&d.name) && !goes_on(d))
        {
            next.insert(d.name.clone(), d.clone());
        }
        let next: Vec<Deployment> = next.into_values().collect();
        // A started deployment's old entry still names the container the phase
        // replaced; forget it first, so the new container is adopted, not restarted.
        if !started.is_empty() {
            let kept: BTreeSet<_> = a
                .deployments
                .iter()
                .filter(|d| goes_on(d))
                .map(|d| &d.name)
                .collect();
            let again = |d: &&Deployment| {
                started.contains(&d.name) && !kept.contains(&d.name) && !switched.contains(&d.name)
            };
            let rest = next.iter().filter(|d| !again(d)).cloned();
            if let Err(e) = self.m.adopt(&self.file(rest.collect())).await {
                eprintln!("adopt: {e}");
            }
        }
        if let Err(e) = self.m.adopt(&self.file(next.clone())).await {
            eprintln!("adopt: {e}");
        }
        // Statuses now, not at the next tick, so the control sees the phase's result at once.
        self.m.reconcile().await;
        let d = Desired {
            plan_id: Some(a.plan_id.clone()),
            deployments: next,
        };
        self.write(&d).await;
        *lock(&self.desired) = d;
    }
}

/// Whether the container that `it` deletes is another one than that of `d`, which stays: one with another content, or its dead twin.
/// The twin is what a crash leaves on a node that went back to 0.5.0 and forth again: that version gives the same content the name
/// without digits. It has to be dead, under one of the two names that only we give, while the other one runs.
fn beside_its_own(d: &Deployment, it: &PlanItem, live: &[Live]) -> bool {
    let Ok(spec) = container_spec(d, None) else {
        return false;
    };
    let Ok(hash) = hash_of(d).map(Some) else {
        return false;
    };
    let Some(l) = live.iter().find(|l| Some(&l.id) == it.container.as_ref()) else {
        return false;
    };
    if l.spec_hash != hash {
        return true;
    }
    let plain = format!("archaic-deploy-{}", d.name);
    let twin = |o: &Live| {
        o.id != l.id
            && o.deployment == d.name
            && o.spec_hash == hash
            && o.state == ContainerState::Running
    };
    matches!(l.state, ContainerState::Exited { .. })
        && l.deployment == d.name
        && (l.name == plain || l.name == spec.name)
        && live.iter().any(twin)
}

/// The action the control sent for `it` (a stop phase runs a move's source as a delete).
fn original(a: &NodeApply, it: &PlanItem) -> Action {
    action_of(a, &it.name, it.action)
}

/// One name may be there twice: what is kept, and an old container of it that goes.
fn action_of(a: &NodeApply, name: &DeploymentName, run: Action) -> Action {
    let of = |i: &&PlanItem| i.name == *name;
    if a.items.iter().filter(of).any(|i| i.action == run) {
        return run;
    }
    a.items.iter().find(of).map_or(run, |i| i.action)
}
