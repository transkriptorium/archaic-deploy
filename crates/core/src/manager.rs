//! The lifecycle: deploy, reconcile, stop, logs, and adoption of running containers.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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
    /// Set under the lock before any await, so two starts of one name cannot both reach the host.
    launching: bool,
}

impl Entry {
    fn new(d: Deployment) -> Self {
        Self {
            d,
            state: State::Pending,
            container: None,
            started_at: None,
            since: 0,
            last_failure: None,
            gpu_memory_mib: None,
            last_used: None,
            restarts: 0,
            launching: false,
        }
    }

    fn url(&self) -> Url {
        let p = &self.d.placement;
        let addr = SocketAddr::new(p.bind.ip(), p.port.into_inner());
        Url::parse(&format!("http://{addr}")).expect("socket address makes a valid url")
    }

    fn go(&mut self, ev: &Event) -> Result<(), ManagerError> {
        self.state = transition(self.state, ev)
            .map_err(|b| ManagerError::BadState(self.d.name.clone(), b.from))?;
        Ok(())
    }

    fn status(&self) -> Status {
        Status {
            name: self.d.name.clone(),
            service: self.d.service,
            state: self.state,
            url: Some(self.url()),
            started_at: self.started_at,
            last_failure: self.last_failure.clone(),
            gpu_memory_mib: self.gpu_memory_mib,
            last_used: self.last_used,
            restarts: self.restarts,
            host: self.d.placement.host.clone(),
        }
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

pub struct Manager {
    hosts: BTreeMap<HostName, Arc<dyn Host>>,
    specs: BTreeMap<HostName, HostSpec>,
    probe: Arc<dyn Probe>,
    clock: Arc<dyn Clock>,
    timing: Timing,
    inner: Mutex<Inner>,
    /// Serialises reconcile passes, so two callers never act on stale snapshots.
    guard: tokio::sync::Mutex<()>,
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
            guard: tokio::sync::Mutex::new(()),
        }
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
        let mut errors = Vec::new();
        {
            let mut g = self.lock();
            for d in &file.deployments {
                let others: Vec<Deployment> = g
                    .entries
                    .values()
                    .filter(|e| e.d.name != d.name)
                    .map(|e| e.d.clone())
                    .collect();
                if let Err(e) = validate_deployment(&self.specs, &others, d) {
                    errors.push(format!("{}: {e}", d.name));
                    continue;
                }
                g.entries
                    .entry(d.name.clone())
                    .or_insert_with(|| Entry::new(d.clone()));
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
            for c in found {
                if c.state != ContainerState::Running {
                    continue;
                }
                let now = self.clock.now();
                let mut g = self.lock();
                if let Some(e) = g.entries.get_mut(&c.deployment)
                    && e.d.placement.host == *hn
                    && e.go(&Event::ContainerStarted).is_ok()
                {
                    e.container = Some(c.id);
                    e.started_at = Some(now);
                    e.since = now;
                }
            }
        }
        let todo: Vec<_> = {
            let g = self.lock();
            file.deployments
                .iter()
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
            if let Err(e @ ManagerError::Host(_)) = self.launch(&name).await {
                errors.push(format!("{name}: {e}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ManagerError::Apply(errors))
        }
    }

    /// Registers `d`, replacing a deployment of the same name (its container is stopped first),
    /// then starts it. Collisions are checked against the OTHER deployments only, so a redeploy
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
                .and_then(|e| Some((e.d.placement.host.clone(), e.container.clone()?)))
        };
        if let Some((host, id)) = old {
            self.host(&host)?.stop(&id).await?;
        }
        let name = d.name.clone();
        {
            let mut g = self.lock();
            Self::refuse_while_launching(&g, &name)?;
            g.entries.insert(name.clone(), Entry::new(d));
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

    pub async fn start(&self, name: &DeploymentName) -> Result<Status, ManagerError> {
        // A failed deployment may still hold a container whose stop failed earlier.
        let (host, leftover) = self.with(name, |e| {
            let left = (e.state == State::Failed)
                .then(|| e.container.clone())
                .flatten();
            (e.d.placement.host.clone(), left)
        })?;
        if let Some(id) = leftover {
            self.host(&host)?.stop(&id).await?;
        }
        self.with(name, |e| match e.state {
            State::Pending => Ok(()),
            State::Failed | State::Stopped => {
                e.restarts += 1;
                e.container = None;
                e.go(&Event::Restart)
            }
            s => Err(ManagerError::BadState(name.clone(), s)),
        })??;
        self.launch(name).await
    }

    /// The start sequence for a `Pending` deployment: fit check, then start the container.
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

    async fn launch_pending(
        &self,
        name: &DeploymentName,
        d: &Deployment,
    ) -> Result<Status, ManagerError> {
        let host = self
            .host(&d.placement.host)
            .inspect_err(|e| self.record(name, e.to_string()))?;
        let gpus = host.gpus().await.map_err(|e| self.host_failed(name, e))?;
        let mib = match check_fit(d, &gpus) {
            Ok(m) => m,
            Err(fe) => {
                self.with(name, |e| {
                    let _ = e.go(&Event::FitRefused(fe.to_string()));
                    e.last_failure = Some(fe.to_string());
                })?;
                return Err(ManagerError::Fit(fe));
            }
        };
        let id = host
            .start(&container_spec(d))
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
                e.last_failure = None;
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

    pub async fn stop(&self, name: &DeploymentName) -> Result<Status, ManagerError> {
        let (host, cid) = self.with(name, |e| (e.d.placement.host.clone(), e.container.clone()))?;
        if let Some(id) = cid {
            self.host(&host)?.stop(&id).await?;
        }
        self.with(name, |e| {
            e.go(&Event::StopRequested)?;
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
                    Some((e.d.clone(), e.state, e.container.clone()?, e.url(), e.since))
                })
                .collect()
        };
        for (d, state, cid, url, since) in live {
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
            let seen = self.probe.probe(&url, d.service).await;
            match evaluate(&Expect::of(&d), &seen) {
                Readiness::Mismatch(m) => {
                    self.fail(name, host, &cid, Event::Mismatch(m.clone()), m, true)
                        .await;
                }
                Readiness::Down if state == State::Ready => {
                    self.react(name, &cid, &Event::HealthDown, |e| e.since = now);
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
                        self.react(name, &cid, &Event::BecameReady, |_| {});
                    }
                }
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

    /// Moves to Failed, optionally stopping the container, and keeps the last log lines.
    async fn fail(
        &self,
        name: &DeploymentName,
        host: &dyn Host,
        cid: &ContainerId,
        ev: Event,
        mut why: String,
        stop: bool,
    ) {
        let tail = host.logs(cid, 20).await.unwrap_or_default();
        let mut stop_failed = false;
        if stop && let Err(e) = host.stop(cid).await {
            why = format!("{why} (stop failed: {e})");
            stop_failed = true;
        }
        if !tail.is_empty() {
            why = format!("{why}\n{}", tail.join("\n"));
        }
        self.react(name, cid, &ev, |e| {
            e.last_failure = Some(why);
            // Keep the id when the stop failed, so a later start or stop can deal with it.
            if !stop_failed {
                e.container = None;
            }
        });
    }

    pub fn statuses(&self) -> Vec<Status> {
        self.lock().entries.values().map(Entry::status).collect()
    }

    pub fn status(&self, name: &DeploymentName) -> Option<Status> {
        self.lock().entries.get(name).map(Entry::status)
    }

    pub async fn logs(
        &self,
        name: &DeploymentName,
        tail: usize,
    ) -> Result<Vec<String>, ManagerError> {
        let (host, state, cid) = self.with(name, |e| {
            (e.d.placement.host.clone(), e.state, e.container.clone())
        })?;
        let cid = cid.ok_or_else(|| ManagerError::BadState(name.clone(), state))?;
        Ok(self.host(&host)?.logs(&cid, tail).await?)
    }

    pub fn touch(&self, name: &DeploymentName) {
        let now = self.clock.now();
        let _ = self.with(name, |e| e.last_used = Some(now));
    }
}
