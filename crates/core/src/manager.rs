//! The lifecycle: deploy, reconcile, stop, logs, and adoption of running containers.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::*;

#[derive(Debug, Clone)]
pub struct Timing {
    pub start_timeout_secs: u64,
    pub unhealthy_restart_secs: u64,
    pub restart_delay_secs: u64,
    pub max_restarts: u32,
    pub tick_secs: u64,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            start_timeout_secs: 1200,
            unhealthy_restart_secs: 600,
            restart_delay_secs: 10,
            max_restarts: 5,
            tick_secs: 15,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub name: DeploymentName,
    pub service: ServiceKind,
    pub state: State,
    pub url: Option<Url>,
    pub started_at: Option<u64>,
    pub last_failure: Option<String>,
    pub gpu_memory_mib: Option<u64>,
    pub last_used: Option<u64>,
    pub restarts: u32,
    pub host: HostName,
    #[serde(default)]
    pub leases: u32,
    /// Stopped by someone, not by the idle timer: nothing but a start, or a container found running, ends it.
    #[serde(default)]
    pub held: bool,
    /// False for a container that this program did not start: it is never stopped or restarted unasked.
    #[serde(default = "yes")]
    pub ours: bool,
}

/// An older peer does not say, and stops what it runs.
fn yes() -> bool {
    true
}

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("unknown deployment {0}")]
    UnknownDeployment(DeploymentName),
    #[error("unknown host {0}")]
    UnknownHost(HostName),
    #[error(transparent)]
    Host(#[from] HostError),
    #[error("{0}")]
    Fit(FitError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("deployment {0} is {1:?}")]
    BadState(DeploymentName, State),
    #[error("apply: {}", .0.join("; "))]
    Apply(Vec<String>),
}

struct Entry {
    d: Deployment,
    state: State,
    container: Option<ContainerId>,
    started_at: Option<u64>,
    /// When the current wait for readiness began; reset when a Ready deployment drops.
    since: u64,
    last_failure: Option<String>,
    gpu_memory_mib: Option<u64>,
    last_used: Option<u64>,
    restarts: u32,
    /// When an `always_on` deployment that died may be restarted; `None` for a fit refusal or a
    /// mismatch, which are never retried.
    retry_at: Option<u64>,
    /// Dropped from Ready: `/health` failing for `unhealthy_restart_secs` restarts it.
    was_ready: bool,
    /// Declared by `apply` (true) or created through `deploy` (false); `apply` only converges the former.
    from_file: bool,
    /// In-flight calls holding a `Lease`; idle-stop waits for zero.
    leases: u32,
    /// Unique per entry, so a `Lease` taken before a redeploy cannot touch the new entry.
    generation: u64,
    /// Set under the lock before any await, so two starts of one name cannot both reach the host.
    launching: bool,
    /// The last failure was a model mismatch.
    mismatched: bool,
    /// See `Status::held`.
    held: bool,
    /// The host the container runs on: the declaration's may be another one by now.
    on: HostName,
    /// The container was started by this program, before a restart of it too (`Manager::set_owner`). One that was
    /// not is served when it answers, and stopped or replaced only when someone asks.
    ours: bool,
    /// Why `d` is not what the file says now.
    stale: Option<String>,
    /// The file no longer has it.
    dropped: bool,
}

impl Entry {
    fn new(d: Deployment, generation: u64) -> Self {
        Self {
            on: d.placement.host.clone(),
            d,
            state: State::Pending,
            container: None,
            started_at: None,
            since: 0,
            last_failure: None,
            gpu_memory_mib: None,
            last_used: None,
            restarts: 0,
            retry_at: None,
            was_ready: false,
            from_file: false,
            leases: 0,
            generation,
            launching: false,
            mismatched: false,
            held: false,
            ours: false,
            stale: None,
            dropped: false,
        }
    }

    fn url(&self) -> Url {
        self.d.placement.url()
    }

    fn go(&mut self, ev: &Event) -> Result<(), ManagerError> {
        self.state = transition(self.state, ev)
            .map_err(|b| ManagerError::BadState(self.d.name.clone(), b.from))?;
        Ok(())
    }

    fn status(&self) -> Status {
        Status {
            name: self.d.name.clone(),
            service: self.d.service.clone(),
            state: self.state,
            url: Some(self.url()),
            started_at: self.started_at,
            last_failure: self.last_failure.clone(),
            gpu_memory_mib: self.gpu_memory_mib,
            last_used: self.last_used,
            restarts: self.restarts,
            host: self.d.placement.host.clone(),
            leases: self.leases,
            held: self.held,
            ours: self.ours || self.container.is_none(),
        }
    }

    /// No container of it is being served or started: it may be declared anew, and take one that runs.
    fn bare(&self) -> bool {
        !self.launching && matches!(self.state, State::Pending | State::Stopped | State::Failed)
    }

    /// Takes a container found running on the declared host, whatever ended the last one.
    fn take(&mut self, c: &ManagedContainer, ours: bool, now: u64) {
        self.state = State::Starting;
        self.on = self.d.placement.host.clone();
        self.ours = ours;
        self.container = Some(c.id.clone());
        self.started_at = Some(now);
        self.since = now;
        self.last_failure = None;
        self.retry_at = None;
        self.was_ready = false;
        self.mismatched = false;
        self.held = false;
    }
}

#[derive(Default)]
struct Inner {
    entries: BTreeMap<DeploymentName, Entry>,
}

/// Clears `Entry::launching` when a launch ends or its future is dropped.
struct LaunchMarker<'a> {
    m: &'a Manager,
    name: &'a DeploymentName,
}

impl Drop for LaunchMarker<'_> {
    fn drop(&mut self) {
        let _ = self.m.with(self.name, |e| e.launching = false);
    }
}

/// See `Manager::lease`.
pub struct Lease {
    m: Arc<Manager>,
    name: DeploymentName,
    /// `None` when the name was unknown: nothing to release.
    generation: Option<u64>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let now = self.m.clock.now();
        let _ = self.m.with(&self.name, |e| {
            if Some(e.generation) == self.generation {
                e.leases -= 1;
                e.last_used = Some(now);
            }
        });
    }
}

/// Reads the declarations as they are now, or says why they can't be read.
pub type Source = dyn Fn() -> Result<DeploymentsFile, String> + Send + Sync;

/// The deployments someone had stopped, or why that is not known.
pub type Held = Result<BTreeSet<DeploymentName>, String>;

pub struct Manager {
    hosts: BTreeMap<HostName, Arc<dyn Host>>,
    specs: BTreeMap<HostName, HostSpec>,
    probe: Arc<dyn Probe>,
    clock: Arc<dyn Clock>,
    timing: Timing,
    inner: Mutex<Inner>,
    /// The fleet id from the deployments file, labelled onto every container started.
    fleet: Mutex<Option<String>>,
    /// Serialises reconcile passes, so two callers never act on stale snapshots.
    guard: tokio::sync::Mutex<()>,
    generations: std::sync::atomic::AtomicU64,
    /// False for look-only managers: reconcile never starts or restarts anything.
    launch_policy: std::sync::atomic::AtomicBool,
    /// Adopt only a container whose spec-hash label matches its declaration (the node).
    adopt_by_hash: std::sync::atomic::AtomicBool,
    /// See `set_beside`.
    beside: std::sync::atomic::AtomicBool,
    source: Mutex<Option<Arc<Source>>>,
    held: Mutex<Held>,
    owner: Option<String>,
}

impl Manager {
    pub fn new(
        hosts: BTreeMap<HostName, Arc<dyn Host>>,
        specs: BTreeMap<HostName, HostSpec>,
        probe: Arc<dyn Probe>,
        clock: Arc<dyn Clock>,
        timing: Timing,
    ) -> Self {
        Self {
            hosts,
            specs,
            probe,
            clock,
            timing,
            inner: Mutex::default(),
            fleet: Mutex::default(),
            guard: tokio::sync::Mutex::new(()),
            generations: std::sync::atomic::AtomicU64::new(0),
            launch_policy: true.into(),
            adopt_by_hash: false.into(),
            beside: false.into(),
            source: Mutex::default(),
            held: Mutex::new(Ok(BTreeSet::new())),
            owner: None,
        }
    }

    pub fn set_fleet(&self, fleet: Option<String>) {
        if let Ok(mut g) = self.fleet.lock() {
            *g = fleet;
        }
    }

    /// With `true`, adoption skips a running container labelled with another spec's hash, so
    /// the declaration is started in its place. Off by default: the agent and server adopt by
    /// name, as they always have, so upgrading them restarts nothing.
    pub fn set_adopt_by_hash(&self, on: bool) {
        self.adopt_by_hash
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// With `true`, for an apply: no other container of a deployment is stopped to make room for its start, as it may be the one
    /// that does the work.
    pub fn set_beside(&self, on: bool) {
        self.beside.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Where a declaration of the file is read again before its container is started or taken over, so that a
    /// restart never brings back what the file no longer says. Without it the declarations of `apply` stand.
    pub fn set_source(&self, f: Arc<Source>) {
        *self.source.lock().unwrap_or_else(PoisonError::into_inner) = Some(f);
    }

    /// The deployments someone had stopped (`Status::held`) before this manager was made: the next `apply` does not
    /// start them. When that is not known it starts none, and says so. One that runs all the same is taken over.
    pub fn set_held(&self, held: Held) {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = held;
    }

    /// The deployments stopped by someone, for `set_held` of the next manager. One of `set_held` that has no valid
    /// declaration now is still among them.
    pub fn held(&self) -> BTreeSet<DeploymentName> {
        let given = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let g = self.lock();
        let given = given.iter().flatten();
        let mut all: BTreeSet<_> = given
            .filter(|n| !g.entries.contains_key(*n))
            .cloned()
            .collect();
        all.extend(
            g.entries
                .values()
                .filter(|e| e.held)
                .map(|e| e.d.name.clone()),
        );
        all
    }

    /// The name this program puts on the containers it starts (`LABEL_STARTED_BY`), to know them after a restart of
    /// it. Without one, a container found running is never taken for its own.
    pub fn set_owner(&mut self, name: &str) {
        self.owner = Some(name.into());
    }

    fn started(&self, c: &ManagedContainer) -> bool {
        // a node's containers are its control's: it may stop them
        self.by_hash()
            || self.owner.is_some() && c.labels.get(LABEL_STARTED_BY) == self.owner.as_ref()
    }

    fn by_hash(&self) -> bool {
        self.adopt_by_hash
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// With `false`, `reconcile` neither launches pending nor restarts failed `always_on` entries.
    pub fn set_launch(&self, launch: bool) {
        self.launch_policy
            .store(launch, std::sync::atomic::Ordering::Relaxed);
    }

    fn next_generation(&self) -> u64 {
        self.generations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with<R>(
        &self,
        name: &DeploymentName,
        f: impl FnOnce(&mut Entry) -> R,
    ) -> Result<R, ManagerError> {
        let mut g = self.lock();
        let e = g
            .entries
            .get_mut(name)
            .ok_or_else(|| ManagerError::UnknownDeployment(name.clone()))?;
        Ok(f(e))
    }

    fn host(&self, name: &HostName) -> Result<Arc<dyn Host>, ManagerError> {
        self.hosts
            .get(name)
            .cloned()
            .ok_or_else(|| ManagerError::UnknownHost(name.clone()))
    }

    /// Records the declared deployments, adopts running labelled containers instead of starting
    /// a second one, and starts the `always_on` deployments that were not adopted.
    pub async fn apply(&self, file: &DeploymentsFile) -> Result<(), ManagerError> {
        self.apply_with(file, true).await
    }

    /// `apply` that launches nothing: declarations are recorded and running containers adopted.
    /// For commands that only look at, stop or read a deployment.
    pub async fn adopt(&self, file: &DeploymentsFile) -> Result<(), ManagerError> {
        self.apply_with(file, false).await
    }

    /// `d` is what `name` is from now on, and `c`, which was just seen ready, is its container. In one step: nobody finds it missing or
    /// loading in between. Whoever holds a lease keeps it. What ran before is not stopped here.
    pub fn take_over(&self, d: Deployment, c: &ManagedContainer) {
        let ours = self.started(c);
        let now = self.clock.now();
        let mut g = self.lock();
        let before = g.entries.get(&d.name);
        if before.is_some_and(|e| e.container.as_ref() == Some(&c.id) && e.state == State::Ready) {
            return;
        }
        let generation = before.map(|e| (e.generation, e.leases));
        let mut e = Entry::new(d, self.next_generation());
        if let Some((generation, leases)) = generation {
            (e.generation, e.leases) = (generation, leases);
        }
        e.from_file = true;
        e.take(c, ours, now);
        e.state = State::Ready;
        e.last_used = Some(now);
        g.entries.insert(e.d.name.clone(), e);
    }

    async fn apply_with(&self, file: &DeploymentsFile, launch: bool) -> Result<(), ManagerError> {
        let mut errors = Vec::new();
        // Validate the whole new set first: an invalid declaration leaves the old one running.
        // Collisions are checked against the other declarations and the API-created entries.
        let mut valid: Vec<&Deployment> = Vec::new();
        {
            let g = self.lock();
            for d in &file.deployments {
                if g.entries.get(&d.name).is_some_and(|e| !e.from_file) {
                    errors.push(format!(
                        "{}: created through the API, not by the file",
                        d.name
                    ));
                    continue;
                }
                let others: Vec<Deployment> = file
                    .deployments
                    .iter()
                    .filter(|o| o.name != d.name)
                    .cloned()
                    .chain(
                        g.entries
                            .values()
                            .filter(|e| !e.from_file && e.d.name != d.name)
                            .map(|e| e.d.clone()),
                    )
                    .collect();
                match validate_deployment(&self.specs, &others, d) {
                    Ok(()) => valid.push(d),
                    Err(e) => errors.push(format!("{}: {e}", d.name)),
                }
            }
        }
        // Converge file-origin entries: a changed (valid) declaration is replaced, stopped then
        // started afresh so its `restarts` and `last_used` reset like a redeploy; a dropped one is
        // stopped and forgotten. API-created entries are left alone.
        let stale: Vec<DeploymentName> = self
            .lock()
            .entries
            .values()
            .filter(|e| e.from_file)
            .filter(
                |e| match file.deployments.iter().find(|d| d.name == e.d.name) {
                    None => true,
                    Some(d) => valid.contains(&d) && *d != e.d,
                },
            )
            .map(|e| e.d.name.clone())
            .collect();
        for name in stale {
            if let Err(e) = self.retire(&name).await {
                errors.push(format!("{name}: {e}"));
            }
        }
        {
            let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
            let mut g = self.lock();
            for d in &valid {
                g.entries.entry(d.name.clone()).or_insert_with(|| {
                    let mut e = Entry::new((*d).clone(), self.next_generation());
                    e.from_file = true;
                    e.held = held.as_ref().map_or(true, |h| h.contains(&d.name));
                    if e.held {
                        e.state = State::Stopped;
                        e.last_failure = held.as_ref().err().map(|why| {
                            format!("not started, as it is not known whether someone stopped it ({why}): start it to run it")
                        });
                    }
                    e
                });
            }
        }
        for (hn, host) in &self.hosts {
            let found = match host.list_managed().await {
                Ok(f) => f,
                Err(e) => {
                    errors.push(format!("host {hn}: {e}"));
                    continue;
                }
            };
            // of two of one deployment the one with its content
            let mut found = found;
            {
                let g = self.lock();
                found.sort_by_key(|c| {
                    let e = g.entries.get(&c.deployment);
                    let hash = e.and_then(|e| hash_of(&e.d).ok());
                    hash.is_none() || c.labels.get(LABEL_SPEC_HASH) != hash.as_ref()
                });
            }
            for c in found {
                if c.state != ContainerState::Running {
                    continue;
                }
                let now = self.clock.now();
                let mut g = self.lock();
                // By hash: a container labelled with another spec's hash is not this
                // declaration's; one without the label (older) is taken as before.
                let by_hash = self.by_hash();
                if let Some(e) = g.entries.get_mut(&c.deployment)
                    && e.d.placement.host == *hn
                    && !e.launching
                    && matches!(e.state, State::Pending | State::Stopped)
                    && (!by_hash
                        || c.labels
                            .get(LABEL_SPEC_HASH)
                            .is_none_or(|h| hash_of(&e.d).ok().as_ref() == Some(h)))
                {
                    e.take(&c, self.started(&c), now);
                }
            }
        }
        let todo: Vec<_> = {
            let g = self.lock();
            valid
                .iter()
                .filter(|_| launch)
                .filter(|d| d.policy.kind == PolicyKind::AlwaysOn)
                .filter(|d| {
                    g.entries
                        .get(&d.name)
                        .is_some_and(|e| e.state == State::Pending)
                })
                .map(|d| d.name.clone())
                .collect()
        };
        for name in todo {
            // A fit refusal is recorded in the status; a host error is too, and is also returned.
            if let Err(e @ ManagerError::Host(_)) = self.wake(&name).await {
                errors.push(format!("{name}: {e}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ManagerError::Apply(errors))
        }
    }

    /// Stops the container of `name` and forgets the deployment; refused while it is launching. On a node it only forgets: what
    /// stops there, a phase of a plan has stopped, and what still runs may be all that does the work.
    async fn retire(&self, name: &DeploymentName) -> Result<(), ManagerError> {
        let (host, cid) = self.with(name, |e| match e.launching {
            true => Err(ManagerError::BadState(name.clone(), e.state)),
            false => Ok((e.on.clone(), e.container.clone())),
        })??;
        if let Some(id) = cid.filter(|_| !self.by_hash()) {
            self.host(&host)?.stop(&id).await?;
        }
        let mut g = self.lock();
        Self::refuse_while_launching(&g, name)?;
        g.entries.remove(name);
        Ok(())
    }

    /// Registers `d`, replacing a deployment of the same name (its container is stopped first),
    /// then starts it. The deployment becomes API-created, even over a file-declared name, and
    /// `apply` no longer converges it. Collisions are checked against the OTHER deployments only, so a redeploy
    /// never collides with the deployment it replaces.
    pub async fn deploy(&self, d: Deployment) -> Result<Status, ManagerError> {
        self.host(&d.placement.host)?;
        if !self.specs.contains_key(&d.placement.host) {
            return Err(ManagerError::UnknownHost(d.placement.host.clone()));
        }
        let old = {
            let g = self.lock();
            let others: Vec<Deployment> = g
                .entries
                .values()
                .filter(|e| e.d.name != d.name)
                .map(|e| e.d.clone())
                .collect();
            validate_deployment(&self.specs, &others, &d)?;
            Self::refuse_while_launching(&g, &d.name)?;
            g.entries
                .get(&d.name)
                .and_then(|e| Some((e.on.clone(), e.container.clone()?)))
        };
        if let Some((host, id)) = old {
            self.host(&host)?.stop(&id).await?;
        }
        let name = d.name.clone();
        {
            let mut g = self.lock();
            Self::refuse_while_launching(&g, &name)?;
            g.entries
                .insert(name.clone(), Entry::new(d, self.next_generation()));
        }
        self.launch(&name).await
    }

    /// Replacing an entry mid-launch would let the old launch's guard clear the new entry's flag.
    fn refuse_while_launching(g: &Inner, name: &DeploymentName) -> Result<(), ManagerError> {
        match g.entries.get(name) {
            Some(e) if e.launching => Err(ManagerError::BadState(name.clone(), e.state)),
            _ => Ok(()),
        }
    }

    /// Starts it because someone asked. One found running is taken over. Fails when its declaration can't be read
    /// anew: an old one is never started in silence.
    pub async fn start(&self, name: &DeploymentName) -> Result<Status, ManagerError> {
        self.start_with(name, true).await
    }

    /// Starts it for a call or a policy: not one that someone stopped, and from the last good declaration when the
    /// file can't be used.
    pub async fn wake(&self, name: &DeploymentName) -> Result<Status, ManagerError> {
        self.start_with(name, false).await
    }

    async fn start_with(&self, name: &DeploymentName, asked: bool) -> Result<Status, ManagerError> {
        let bad = |s: State| ManagerError::BadState(name.clone(), s);
        self.with(name, |e| e.bare().then_some(()).ok_or_else(|| bad(e.state)))??;
        let seen = self.look(Some(name)).await;
        // A failed deployment may still hold a container: one whose stop failed, or that is not ours.
        let (host, leftover) = match self.with(name, |e| {
            if !e.bare() {
                return Ok(Err(e.status()));
            }
            if e.held && !asked {
                return Err(bad(e.state));
            }
            if let Some(why) = e.stale.clone().filter(|_| asked || e.dropped) {
                e.last_failure = Some(why.clone());
                return Err(ManagerError::Apply(vec![format!("{name}: {why}")]));
            }
            Ok(Ok((e.on.clone(), e.container.clone())))
        })?? {
            Ok(x) => x,
            Err(taken) => return Ok(taken),
        };
        if let Some(id) = leftover {
            self.host(&host)?.stop(&id).await?;
        }
        self.with(name, |e| match e.state {
            // stopped by someone meanwhile
            s if e.held && !asked => Err(bad(s)),
            State::Pending => Ok(()),
            State::Failed | State::Stopped => {
                e.restarts += 1;
                e.mismatched = false;
                e.held = false;
                e.container = None;
                e.retry_at = None;
                e.was_ready = false;
                e.go(&Event::Restart)
            }
            s => Err(bad(s)),
        })??;
        // a host whose containers are not known may run one already
        seen.map_err(|e| self.host_failed(name, e))?;
        self.launch(name).await
    }

    /// Reads the declarations again for the deployments that run nothing. One that is not valid beside the others
    /// of the file, or all when the file can't be read, keeps the declaration it has.
    fn refresh(&self) {
        let source = self
            .source
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let open = |e: &Entry| e.from_file && e.bare();
        let Some(read) = source
            .filter(|_| self.lock().entries.values().any(open))
            .map(|f| f())
        else {
            return;
        };
        let mut g = self.lock();
        let empty = Vec::new();
        let file = read.as_ref().map_or(&empty, |f| &f.deployments);
        let declared = |n: &DeploymentName| file.iter().find(|d| d.name == *n);
        let api: Vec<Deployment> = g
            .entries
            .values()
            .filter(|e| !e.from_file && declared(&e.d.name).is_none())
            .map(|e| e.d.clone())
            .collect();
        for e in g.entries.values_mut().filter(|e| open(e)) {
            let new = match (&read, declared(&e.d.name)) {
                (Err(why), _) => Err(format!("the deployments file can't be read: {why}")),
                (_, None) => Err("it is no longer in the deployments file".into()),
                (_, Some(d)) => {
                    let others = file.iter().filter(|o| o.name != d.name).chain(&api);
                    let others: Vec<Deployment> = others.cloned().collect();
                    validate_deployment(&self.specs, &others, d)
                        .map(|()| d.clone())
                        .map_err(|why| {
                            format!("its declaration in the deployments file is not valid: {why}")
                        })
                }
            };
            e.dropped = read.is_ok() && declared(&e.d.name).is_none();
            match new {
                Ok(d) => {
                    e.d = d;
                    e.stale = None;
                }
                Err(why) => {
                    if e.dropped && !e.held {
                        e.last_failure = Some(why.clone());
                    }
                    e.stale = Some(why);
                }
            }
        }
    }

    /// What became of the deployments that run nothing (or of `only`): the declaration is read again, a container
    /// found running is taken over, and one that is gone was removed by someone, as a crash leaves it behind.
    /// Returns the error of a host that did not answer.
    async fn look(&self, only: Option<&DeploymentName>) -> Result<(), HostError> {
        // a node's containers are its control's: what is missing there is started again
        if self.by_hash() {
            return Ok(());
        }
        self.refresh();
        let bare: Vec<_> = {
            let g = self.lock();
            let of = |e: &Entry| (e.d.clone(), e.url(), e.on.clone(), e.container.clone());
            let wanted = |e: &&Entry| e.bare() && only.is_none_or(|n| e.d.name == *n);
            g.entries.values().filter(wanted).map(of).collect()
        };
        let mut hosts = BTreeMap::new();
        for (d, _, on, had) in &bare {
            for hn in [Some(&d.placement.host), had.as_ref().map(|_| on)]
                .into_iter()
                .flatten()
            {
                if !hosts.contains_key(hn)
                    && let Ok(h) = self.host(hn)
                {
                    hosts.insert(hn.clone(), h.list_managed().await);
                }
            }
        }
        let mut answer = Ok(());
        for (d, url, on, had) in &bare {
            let found = match hosts.get(&d.placement.host) {
                Some(Ok(f)) => f,
                Some(Err(e)) => {
                    answer = Err(e.clone());
                    continue;
                }
                None => continue,
            };
            let hash = hash_of(d).ok();
            let runs = found
                .iter()
                .filter(|c| c.deployment == d.name && c.state == ContainerState::Running)
                .max_by_key(|c| c.labels.get(LABEL_SPEC_HASH) == hash.as_ref());
            if let Some(c) = runs {
                // the one that failed is taken back only when it answers as declared
                if had.as_ref() == Some(&c.id)
                    && evaluate(
                        &Expect::of(d),
                        &self.probe.probe(url, d.service.clone()).await,
                    ) != Readiness::Ready
                {
                    continue;
                }
                let now = self.clock.now();
                let _ = self.with(&d.name, |e| {
                    if e.bare() && e.container == *had {
                        e.take(c, self.started(c), now);
                    }
                });
            } else if let (Some(id), Some(Ok(there))) = (had, hosts.get(on))
                && !there
                    .iter()
                    .any(|c| c.id == *id && c.state != ContainerState::Missing)
            {
                let _ = self.with(&d.name, |e| {
                    if e.bare() && e.container == *had {
                        e.state = State::Stopped;
                        e.held = true;
                        e.container = None;
                        e.retry_at = None;
                        e.last_failure = Some(
                            "its container was removed by someone else; start it to run it again"
                                .into(),
                        );
                    }
                });
            }
        }
        answer
    }

    /// The start sequence for a `Pending` deployment: fit check, then start the container, in the place of any
    /// other of its name.
    async fn launch(&self, name: &DeploymentName) -> Result<Status, ManagerError> {
        let d = self.with(name, |e| match e.state {
            State::Pending if !e.launching => {
                e.launching = true;
                Ok(e.d.clone())
            }
            s => Err(ManagerError::BadState(name.clone(), s)),
        })??;
        // Cleared on drop too, so a cancelled launch does not wedge the deployment.
        let _marker = LaunchMarker { m: self, name };
        self.launch_pending(name, &d).await
    }

    /// A failure is kept in `last_failure` so the deployment is not silently Pending.
    fn record(&self, name: &DeploymentName, why: String) {
        let _ = self.with(name, |x| x.last_failure = Some(why));
    }

    fn host_failed(&self, name: &DeploymentName, e: HostError) -> ManagerError {
        self.record(name, e.to_string());
        e.into()
    }

    /// Before a start: another container of the deployment that has ended goes, and one that runs when `goes` says so.
    async fn clear(
        &self,
        host: &dyn Host,
        spec: &ContainerSpec,
        goes: impl Fn(&ManagedContainer) -> bool,
    ) {
        for c in host.list_managed().await.unwrap_or_default() {
            let own = spec.labels.get(LABEL_DEPLOYMENT).map(String::as_str)
                == Some(c.deployment.as_ref())
                && c.labels.get(LABEL_FLEET) == spec.labels.get(LABEL_FLEET);
            let runs = c.state == ContainerState::Running;
            if own && c.name != spec.name && (!runs || goes(&c)) {
                // if it cannot be stopped, the start says what is in the way
                let _ = host.stop(&c.id).await;
            }
        }
    }

    async fn launch_pending(
        &self,
        name: &DeploymentName,
        d: &Deployment,
    ) -> Result<Status, ManagerError> {
        let host = self
            .host(&d.placement.host)
            .inspect_err(|e| self.record(name, e.to_string()))?;
        let fleet = self.fleet.lock().ok().and_then(|g| g.clone());
        let mut spec = container_spec(d, fleet.as_deref())
            .map_err(|e| self.host_failed(name, HostError::Other(e.to_string())))?;
        if let Some(o) = &self.owner {
            spec.labels.insert(LABEL_STARTED_BY.into(), o.clone());
        }
        let fits = async || {
            let gpus = host.gpus().await.map_err(|e| self.host_failed(name, e))?;
            Ok::<_, ManagerError>(check_fit(d, &gpus))
        };
        let mut fit = fits().await?;
        // a new one that never got ready may still have the room of the one that a node has to bring back
        if fit.is_err() && self.by_hash() && !self.beside.load(std::sync::atomic::Ordering::Relaxed)
        {
            self.clear(host.as_ref(), &spec, |_| true).await;
            fit = fits().await?;
        }
        let mib = match fit {
            Ok(m) => m,
            Err(fe) => {
                self.with(name, |e| {
                    let _ = e.go(&Event::FitRefused(fe.to_string()));
                    e.last_failure = Some(fe.to_string());
                })?;
                return Err(ManagerError::Fit(fe));
            }
        };
        // This one takes its place. An apply decides itself what runs side by side. A node that died in the middle of a change
        // finds what was left, and two never run that have one port or write to one folder.
        let apply = self.beside.load(std::sync::atomic::Ordering::Relaxed);
        let mounts = match &d.settings {
            Settings::Vllm(s) => &s.mounts,
            Settings::Service(s) => &s.mounts,
        };
        let writes = mounts.iter().any(|m| !m.read_only && !m.scratch);
        let port = d.placement.port.into_inner();
        let goes =
            |c: &ManagedContainer| !self.by_hash() || !apply && (writes || c.port == Some(port));
        self.clear(host.as_ref(), &spec, goes).await;
        let id = host
            .start(&spec)
            .await
            .map_err(|e| self.host_failed(name, e))?;
        let now = self.clock.now();
        let kept = id.clone();
        let r = self
            .with(name, |e| {
                e.go(&Event::ContainerStarted)?;
                e.container = Some(kept);
                e.started_at = Some(now);
                e.since = now;
                e.gpu_memory_mib = Some(mib);
                let old = |why| format!("started from the last good declaration: {why}");
                e.last_failure = e.stale.clone().map(old);
                e.on = d.placement.host.clone();
                e.ours = true;
                Ok(e.status())
            })
            .and_then(|r| r);
        if r.is_err() {
            // The deployment changed while the container started (stopped, say): do not orphan it.
            let stopped = host.stop(&id).await;
            self.record(
                name,
                format!(
                    "started {} but the deployment changed; stop: {stopped:?}",
                    id.0
                ),
            );
        }
        r
    }

    /// Stops it for good: only `start`, or a container someone else starts, ends it.
    pub async fn stop(&self, name: &DeploymentName) -> Result<Status, ManagerError> {
        self.stop_with(name, true).await
    }

    async fn stop_with(&self, name: &DeploymentName, held: bool) -> Result<Status, ManagerError> {
        if held {
            // one that someone started since the last pass
            self.look(Some(name)).await?;
        }
        // Held from here on: a pass that sees the container exit does not take it for a crash.
        let (host, cid, before) = self.with(name, |e| {
            let before = std::mem::replace(&mut e.held, held);
            (e.on.clone(), e.container.clone(), before)
        })?;
        if let Some(id) = &cid
            && let Err(e) = self.host(&host)?.stop(id).await
        {
            // unless it was removed all the same, which is a stop
            self.with(name, |x| x.held = x.state == State::Stopped || before)?;
            return Err(e.into());
        }
        self.with(name, |e| {
            if e.state != State::Stopped {
                e.go(&Event::StopRequested)?;
            }
            e.held = held;
            e.last_failure = e.last_failure.take().filter(|_| !held);
            e.container = None;
            Ok(e.status())
        })?
    }

    /// One pass over every deployment that has a container. Passes never overlap.
    pub async fn reconcile(&self) {
        let _pass = self.guard.lock().await;
        let live: Vec<_> = {
            let g = self.lock();
            g.entries
                .values()
                .filter(|e| matches!(e.state, State::Starting | State::Loading | State::Ready))
                .filter_map(|e| {
                    Some((
                        e.d.clone(),
                        e.state,
                        e.container.clone()?,
                        e.url(),
                        e.since,
                        e.was_ready,
                    ))
                })
                .collect()
        };
        for (d, state, cid, url, since, was_ready) in live {
            let Ok(host) = self.host(&d.placement.host) else {
                continue;
            };
            let host = host.as_ref();
            let name = &d.name;
            match host.state(&cid).await {
                Err(_) => continue,
                Ok(ContainerState::Missing) => {
                    let why = "container is missing".to_string();
                    let ev = Event::ContainerGone(why.clone());
                    self.fail(name, host, &cid, ev, why, false).await;
                    continue;
                }
                Ok(ContainerState::Exited { code }) => {
                    let why = format!("container exited with code {code}");
                    let ev = Event::ContainerGone(why.clone());
                    self.fail(name, host, &cid, ev, why, false).await;
                    continue;
                }
                Ok(ContainerState::Running) => {}
            }
            let now = self.clock.now();
            let timed_out = now.saturating_sub(since) > self.timing.start_timeout_secs;
            let seen = self.probe.probe(&url, d.service.clone()).await;
            match evaluate(&Expect::of(&d), &seen) {
                Readiness::Mismatch(m) => {
                    self.fail(name, host, &cid, Event::Mismatch(m.clone()), m, true)
                        .await;
                }
                Readiness::Down if state == State::Ready => {
                    self.react(name, &cid, &Event::HealthDown, |e| {
                        e.since = now;
                        e.was_ready = true;
                    });
                }
                Readiness::Down
                    if was_ready
                        && d.policy.kind == PolicyKind::AlwaysOn
                        && now.saturating_sub(since) >= self.timing.unhealthy_restart_secs =>
                {
                    let why = format!("unhealthy for {}s", self.timing.unhealthy_restart_secs);
                    self.fail(name, host, &cid, Event::StartTimeout, why, true)
                        .await;
                    // Restart at once: the wait for the delay already happened.
                    let _ = self.with(name, |e| {
                        if e.ours {
                            e.retry_at = Some(now);
                        }
                    });
                }
                Readiness::Down | Readiness::Loading if timed_out && state != State::Ready => {
                    let why = format!("not ready after {}s", self.timing.start_timeout_secs);
                    self.fail(name, host, &cid, Event::StartTimeout, why, true)
                        .await;
                }
                Readiness::Down => {}
                Readiness::Loading => {
                    if state == State::Starting {
                        self.react(name, &cid, &Event::HealthUp, |_| {});
                    }
                }
                Readiness::Ready => {
                    if state == State::Starting {
                        self.react(name, &cid, &Event::HealthUp, |_| {});
                    }
                    if state != State::Ready {
                        self.react(name, &cid, &Event::BecameReady, |e| {
                            e.restarts = 0;
                            e.was_ready = false;
                            // The idle timer starts when it is ready, not when the load began.
                            e.last_used = Some(now);
                        });
                    }
                }
            }
        }
        let _ = self.look(None).await;
        self.apply_policies().await;
    }

    /// The policies: restart `always_on` after a death, stop idle `on_demand`.
    async fn apply_policies(&self) {
        let now = self.clock.now();
        let (restart, pending, idle): (Vec<_>, Vec<_>, Vec<_>) = {
            let g = self.lock();
            let pick = |f: &dyn Fn(&Entry) -> bool| -> Vec<DeploymentName> {
                g.entries
                    .values()
                    .filter(|e| f(e))
                    .map(|e| e.d.name.clone())
                    .collect()
            };
            let always = |e: &Entry| e.d.policy.kind == PolicyKind::AlwaysOn;
            (
                pick(&|e| {
                    always(e)
                        && !e.dropped
                        && e.state == State::Failed
                        && e.restarts < self.timing.max_restarts
                        && e.retry_at.is_some_and(|t| now >= t)
                }),
                // A restart whose start hit a host error stays Pending: try again.
                pick(&|e| {
                    always(e)
                        && !e.dropped
                        && e.state == State::Pending
                        && !e.launching
                        && e.restarts < self.timing.max_restarts
                        && e.retry_at.is_none_or(|t| now >= t)
                }),
                pick(&|e| {
                    let last = e.last_used.or(e.started_at).unwrap_or(now);
                    e.state == State::Ready
                        && e.ours
                        && e.leases == 0
                        && e.d
                            .policy
                            .idle_stop_minutes
                            .is_some_and(|m| now.saturating_sub(last) >= u64::from(m.get()) * 60)
                }),
            )
        };
        let max = self.timing.max_restarts;
        {
            let mut g = self.lock();
            for e in g.entries.values_mut().filter(|e| {
                e.d.policy.kind == PolicyKind::AlwaysOn
                    && e.restarts >= max
                    && (e.state == State::Pending
                        || e.state == State::Failed && e.retry_at.is_some())
            }) {
                let why = e.last_failure.take().unwrap_or_default();
                e.last_failure = Some(if why.starts_with("gave up") {
                    why
                } else {
                    format!("gave up after {max} restarts: {why}")
                });
            }
        }
        if !self
            .launch_policy
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        for name in restart {
            let _ = self.wake(&name).await;
        }
        for name in pending {
            // Counts toward the cap and waits the delay, so a dead host is not hammered.
            let delay = self.timing.restart_delay_secs;
            let _ = self.with(&name, |e| {
                e.restarts += 1;
                e.retry_at = Some(now + delay);
            });
            let _ = self.wake(&name).await;
        }
        for name in idle {
            let _ = self.stop_with(&name, false).await;
        }
    }

    /// Loops `reconcile` every `tick_secs` until `shutdown` turns true. Containers are left running.
    pub async fn run(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        while !*shutdown.borrow() {
            self.reconcile().await;
            let tick = std::time::Duration::from_secs(self.timing.tick_secs);
            tokio::select! {
                () = tokio::time::sleep(tick) => {}
                r = shutdown.changed() => if r.is_err() { return },
            }
        }
    }

    /// Applies `ev` only if the entry still holds `cid`; a stop or redeploy that ran meanwhile wins.
    fn react(
        &self,
        name: &DeploymentName,
        cid: &ContainerId,
        ev: &Event,
        f: impl FnOnce(&mut Entry),
    ) {
        let mut g = self.lock();
        if let Some(e) = g.entries.get_mut(name)
            && e.container.as_ref() == Some(cid)
            && e.go(ev).is_ok()
        {
            f(e);
        }
    }

    /// Moves to Failed, optionally stopping the container. The reason says how to see the log and holds nothing of it: a reason
    /// goes into answers and records, and a log can hold secrets.
    async fn fail(
        &self,
        name: &DeploymentName,
        host: &dyn Host,
        cid: &ContainerId,
        ev: Event,
        mut why: String,
        stop: bool,
    ) {
        let mismatch = matches!(ev, Event::Mismatch(_));
        let left = stop && !self.with(name, |e| e.ours).unwrap_or(true);
        let mut stopped = false;
        if left {
            why = format!(
                "{why}. It is left running, as this program did not start it, and it gets no calls until it answers \
                 as declared. Starting it replaces it"
            );
        } else if stop {
            match host.stop(cid).await {
                Ok(()) => stopped = true,
                Err(e) => why = format!("{why} (stop failed: {e})"),
            }
        }
        let own = self.with(name, |e| container_spec(&e.d, None).map(|s| s.name));
        let own = own
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| cid.0.clone());
        why += &match (stopped, left) {
            (true, _) => format!(
                "; its log is gone with it; `docker logs -f {own}` shows it during the next start"
            ),
            // it may have another name
            (_, true) => format!("; `docker logs {}` shows its log", cid.0),
            _ => format!("; `docker logs {own}` shows its log"),
        };
        let retry = (!mismatch && !left).then(|| self.clock.now() + self.timing.restart_delay_secs);
        self.react(name, cid, &ev, |e| {
            e.retry_at = retry;
            // no call starts, and so replaces, one that is left running
            e.mismatched = mismatch || left;
            e.last_failure = Some(why);
            // Kept when it was not stopped: a later look, start or stop deals with it. A node does not look.
            if stopped || !stop && self.by_hash() {
                e.container = None;
            }
        });
    }

    pub fn statuses(&self) -> Vec<Status> {
        self.lock().entries.values().map(Entry::status).collect()
    }

    /// Every deployment as it is declared now, which `set_source` may have changed since `apply`, with its status.
    pub fn declared(&self) -> Vec<(Deployment, Status)> {
        let g = self.lock();
        let both = |e: &Entry| (e.d.clone(), e.status());
        g.entries.values().map(both).collect()
    }

    pub fn status(&self, name: &DeploymentName) -> Option<Status> {
        self.lock().entries.get(name).map(Entry::status)
    }

    /// With its status, the container that it is about: only this one was asked whether it is ready.
    pub fn status_of(&self, name: &DeploymentName) -> Option<(Status, Option<ContainerId>)> {
        let g = self.lock();
        let e = g.entries.get(name)?;
        Some((e.status(), e.container.clone()))
    }

    pub async fn logs(
        &self,
        name: &DeploymentName,
        tail: usize,
    ) -> Result<Vec<String>, ManagerError> {
        let (host, state, cid) =
            self.with(name, |e| (e.on.clone(), e.state, e.container.clone()))?;
        let cid = cid.ok_or_else(|| ManagerError::BadState(name.clone(), state))?;
        Ok(self.host(&host)?.logs(&cid, tail).await?)
    }

    /// Holds `name` busy: idle-stop never stops it while a lease is alive, and dropping the lease
    /// counts as use. The gateway (and `ensure`) should hold one for each call. A redeploy that
    /// replaces the entry meanwhile drops the old lease's claim: its release is then a no-op.
    pub fn lease(self: &Arc<Self>, name: &DeploymentName) -> Lease {
        let generation = self
            .with(name, |e| {
                e.leases += 1;
                e.generation
            })
            .ok();
        Lease {
            generation,
            m: self.clone(),
            name: name.clone(),
        }
    }

    fn resolve_in(inner: &Inner, need: &Need) -> Resolution {
        // one that the file no longer has is not started
        let there = || inner.entries.values().filter(|e| !(e.dropped && e.bare()));
        let statuses: Vec<Status> = there().map(Entry::status).collect();
        let cands: Vec<Candidate> = there()
            .zip(&statuses)
            .map(|(e, status)| Candidate {
                deployment: &e.d,
                status,
                mismatched: e.state == State::Failed && e.mismatched,
            })
            .collect();
        resolve(need, &cands)
    }

    /// Resolves `need` against the current deployments.
    pub fn resolve(&self, need: &Need) -> Resolution {
        Self::resolve_in(&self.lock(), need)
    }

    /// `resolve`, but a `Ready` pick is touched, and leased when `claim` is given, under the same
    /// lock, so idle-stop cannot land between the pick and the claim.
    fn pick(&self, need: &Need, claim: Option<&Arc<Self>>) -> (Resolution, Option<Lease>) {
        let mut inner = self.lock();
        let r = Self::resolve_in(&inner, need);
        let mut lease = None;
        if let Resolution::Ready(ep) = &r
            && let Some(e) = inner.entries.get_mut(&ep.name)
        {
            e.last_used = Some(self.clock.now());
            lease = claim.map(|m| {
                e.leases += 1;
                Lease {
                    m: m.clone(),
                    name: ep.name.clone(),
                    generation: Some(e.generation),
                }
            });
        }
        (r, lease)
    }

    /// `resolve` that also leases a `Ready` pick atomically.
    pub fn resolve_leased(self: &Arc<Self>, need: &Need) -> (Resolution, Option<Lease>) {
        self.pick(need, Some(self))
    }

    /// Returns an endpoint for `need`, starting an `on_demand` deployment and waiting up to `wait`
    /// for it. Nothing holds the model up afterwards: use `ensure_leased` when idle-stop could race.
    pub async fn ensure(&self, need: &Need, wait: Duration) -> Result<Endpoint, NeedError> {
        self.ensure_with(need, wait, None).await.map(|(e, _)| e)
    }

    /// `ensure`, plus a `Lease` on the endpoint, taken as soon as the deployment is known. Callers
    /// should hold the lease for as long as they use the endpoint, so idle-stop never stops the
    /// model under them.
    pub async fn ensure_leased(
        self: &Arc<Self>,
        need: &Need,
        wait: Duration,
    ) -> Result<(Endpoint, Lease), NeedError> {
        let (e, lease) = self.ensure_with(need, wait, Some(self)).await?;
        Ok((e, lease.expect("a claim was requested")))
    }

    /// The recorded reason when a launch failed on the host and nobody is launching now.
    fn pending_failure(&self, name: &DeploymentName) -> Option<String> {
        self.with(name, |e| {
            (e.state == State::Pending && !e.launching)
                .then(|| e.last_failure.clone())
                .flatten()
        })
        .ok()
        .flatten()
    }

    async fn ensure_with(
        &self,
        need: &Need,
        wait: Duration,
        claim: Option<&Arc<Self>>,
    ) -> Result<(Endpoint, Option<Lease>), NeedError> {
        let (picked, mut lease) = self.pick(need, claim);
        let name = match picked {
            Resolution::Ready(e) => return Ok((e, lease)),
            Resolution::Startable(n) => {
                lease = claim.map(|m| m.lease(&n));
                match self.wake(&n).await {
                    Ok(_) => {}
                    // A concurrent ensure won the start: wait for it like it does.
                    Err(ManagerError::BadState(
                        _,
                        State::Pending | State::Starting | State::Loading,
                    )) => {}
                    Err(e) => {
                        return Err(match e {
                            ManagerError::Host(h) => NeedError::Host(h),
                            ManagerError::BadState(_, state) => NeedError::NotReady {
                                reason: self.status(&n).and_then(|s| s.last_failure),
                                name: n,
                                state,
                            },
                            e => match self.pending_failure(&n) {
                                Some(reason) => NeedError::Failed { name: n, reason },
                                None => NeedError::Manager(e.to_string()),
                            },
                        });
                    }
                }
                n
            }
            // Someone else is already bringing it up: wait for that too.
            Resolution::Unavailable(NeedError::NotReady {
                name,
                state: State::Starting | State::Loading,
                ..
            }) => {
                lease = claim.map(|m| m.lease(&name));
                name
            }
            Resolution::Unavailable(e) => return Err(e),
        };
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            self.reconcile().await;
            let now = self.clock.now();
            let s = self
                .with(&name, |e| {
                    if e.state == State::Ready {
                        e.last_used = Some(now);
                    }
                    e.status()
                })
                .map_err(|_| NeedError::NoDeployment(need.clone()))?;
            match s.state {
                State::Ready => {
                    let url = s.url.expect("a managed deployment has a url");
                    return Ok((Endpoint { name, url }, lease));
                }
                State::Failed => {
                    let reason = s.last_failure.unwrap_or_else(|| "unknown".into());
                    return Err(NeedError::Failed { name, reason });
                }
                State::Stopped => {
                    return Err(NeedError::NotReady {
                        name,
                        state: s.state,
                        reason: s.last_failure,
                    });
                }
                State::Pending => {
                    // A host-side launch failure leaves it Pending with the reason recorded.
                    if let Some(reason) = self.pending_failure(&name) {
                        return Err(NeedError::Failed { name, reason });
                    }
                    // Otherwise another caller's launch is in flight; the deadline bounds the wait.
                }
                State::Starting | State::Loading => {}
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(NeedError::Timeout {
                    name,
                    state: s.state,
                });
            }
            tokio::time::sleep(left.min(Duration::from_secs(self.timing.tick_secs))).await;
        }
    }

    pub fn touch(&self, name: &DeploymentName) {
        let now = self.clock.now();
        let _ = self.with(name, |e| e.last_used = Some(now));
    }
}
