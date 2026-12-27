//! The node's loop: dial the control, serve the node router over the tunnel,
//! heartbeat; when the tunnel ends, wait and dial again.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archaic_deploy_agent::Sampler;
use archaic_deploy_catalogue::Store;
use archaic_deploy_core::types::HostName;
use archaic_deploy_core::{Clock, Host, Probe, ReadContainers, Timing};
use archaic_deploy_fleet::wire::{Heartbeat, NodeEvent, RotateRequest};
use archaic_deploy_fleet::{ALPN_NODE, Fingerprint, Identity, Limits, Pins, client_config, dial};
use axum::http::StatusCode;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::apply::Node;
use crate::hardware::hardware;
use crate::owned::owned_containers;
use crate::policy::PolicyHost;
use crate::routes::Fail;
use crate::state::{ControlPin, KEY_STEM, NEXT_STEM, NodeState, remove_next, save_pin};
use crate::update::Updater;

/// A node key this old rotates by itself.
pub const MAX_KEY_AGE_DAYS: u32 = 365;

/// How often models are marked as in use and old ones removed.
const CLEAN_EVERY: Duration = Duration::from_secs(3600);

/// `archaic-deploy-node rotate`: the pending next key's fingerprint, made now
/// when there is none. The running daemon announces it on its next heartbeat.
pub fn rotate(dir: &Path) -> Result<Fingerprint, String> {
    let state = NodeState::load(dir)?;
    pending_next(dir, &state.control.node).map(|n| n.fingerprint())
}

/// The next key on disk, or a new one written there (0600, through a rename).
fn pending_next(dir: &Path, node: &HostName) -> Result<Identity, String> {
    if let Ok(next) = Identity::load(dir, NEXT_STEM) {
        return Ok(next);
    }
    let next = Identity::generate(node.as_ref());
    next.save(dir, NEXT_STEM).map_err(|e| e.to_string())?;
    Ok(next)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub struct RunCfg {
    pub state: NodeState,
    pub heartbeat: Duration,
    /// First and longest wait between dials.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    pub allow_registries: Vec<String>,
    pub mount_roots: Vec<PathBuf>,
    /// The Manager's timing; `start_timeout_secs` also bounds an apply's wait for ready.
    pub timing: Timing,
    /// Reads the containers for `GET /node/v1/figures`; without it their figures are not known.
    pub containers: Option<Arc<dyn ReadContainers>>,
    /// Tell the control of the machine's other containers too, not only of this fleet's.
    pub tell_all_containers: bool,
    /// How often the Manager reconciles, control or not.
    pub tick: Duration,
    /// How often an apply polls for ready.
    pub poll: Duration,
    /// How long one image pull may take before the phase gives up on it.
    pub pull_timeout: Duration,
    /// How long a service may take to answer a proxied request's head.
    pub svc_timeout: Duration,
    /// The most bytes a proxied request or response body may carry.
    pub svc_max_body: usize,
    /// How long an old container may go on with its last calls after a new one has taken over.
    pub drain: Duration,
    /// Where models lie on this machine. Its folder must be one of the policy's read-only roots.
    pub weights: Option<Arc<Store>>,
    /// The node's own updates: who is in charge and what it may be replaced by.
    pub updater: Arc<Updater>,
}

impl RunCfg {
    pub fn new(state: NodeState) -> RunCfg {
        let timing = Timing::default();
        let updater = Updater::off(&state.dir, "not set up here");
        RunCfg {
            updater,
            state,
            heartbeat: Duration::from_secs(5),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            allow_registries: vec![],
            mount_roots: vec![],
            containers: None,
            tell_all_containers: false,
            tick: Duration::from_secs(timing.tick_secs),
            timing,
            poll: Duration::from_secs(2),
            pull_timeout: Duration::from_secs(30 * 60),
            svc_timeout: Duration::from_secs(10 * 60),
            svc_max_body: 1 << 30,
            drain: Duration::from_secs(600),
            weights: None,
        }
    }
}

/// What is listed, and how it stands, both of one moment. With a list from before a start and what stands from after it, it would say
/// "ready" of what it does not list, and a plan would start it again. So it is listed again until nothing has changed meanwhile;
/// after three times it is as it is.
async fn of_one_moment<L: PartialEq, S, F: Future<Output = L>>(
    list: impl Fn() -> F,
    stands: impl Fn() -> S,
) -> (L, S) {
    let mut listed = list().await;
    let mut standing = stands();
    for _ in 0..3 {
        let now = list().await;
        let same = now == listed;
        listed = now;
        if same {
            break;
        }
        standing = stands();
    }
    (listed, standing)
}

pub(crate) struct Ctx {
    pub(crate) node: Arc<Node>,
    roots: Vec<PathBuf>,
    pub(crate) figures: Arc<Sampler>,
    pub(crate) every: Duration,
    seq: AtomicU64,
    key_created: AtomicU64,
    pub(crate) dir: PathBuf,
    node_name: HostName,
    /// The pinned control keys, shared with the TLS config.
    pins: Pins,
    control: Mutex<ControlPin>,
    /// The next key the control acknowledged: the next dial uses it.
    acked: Mutex<Option<Arc<Identity>>>,
    /// Drop the tunnel and dial again (on the acknowledged key).
    pub(crate) redial: Notify,
    pub(crate) unpaired: Notify,
    pub(crate) gone: std::sync::atomic::AtomicBool,
    pub(crate) svc_timeout: Duration,
    pub(crate) svc_max_body: usize,
    /// The control says its version, so it can read what an older one refuses.
    pub(crate) knows: std::sync::atomic::AtomicBool,
    /// The control asked for the node's own update report in the heartbeat.
    pub(crate) updates: std::sync::atomic::AtomicBool,
    pub(crate) updater: Arc<Updater>,
}

impl Ctx {
    pub(crate) async fn heartbeat(&self) -> Heartbeat {
        let host = self.node.host();
        // A host that cannot answer reports nothing, and the beat still goes out.
        let gpus = host.gpus().await.unwrap_or_else(|e| {
            eprintln!("gpus: {e}");
            vec![]
        });
        let (of, fleet) = (host.as_ref(), self.node.fleet());
        let list = move || async move {
            let all = owned_containers(of, fleet).await;
            all.unwrap_or_else(|e| {
                eprintln!("containers: {e}");
                vec![]
            })
        };
        // the plan first: whoever reads its name in a heartbeat finds its services there too
        let stands = || {
            let old = self.node.drain.standing();
            (
                self.node.desired_plan(),
                self.node.manager().statuses(),
                old,
            )
        };
        let (containers, (desired_plan, statuses, mut draining)) =
            of_one_moment(list, stands).await;
        let roots = self.roots.clone();
        let hardware = tokio::task::spawn_blocking(move || hardware(&roots, &gpus))
            .await
            .expect("hardware probe");
        let now = self.node.now();
        if !self.knows.load(Ordering::Relaxed) {
            draining.clear();
        }
        Heartbeat {
            draining,
            seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            at: now,
            hardware,
            containers,
            statuses,
            desired_plan,
            key_age_days: (now.saturating_sub(self.key_created.load(Ordering::Relaxed)) / 86_400)
                as u32,
            update: self
                .updates
                .load(Ordering::Relaxed)
                .then(|| self.updater.report()),
        }
    }

    /// One heartbeat, then `rotate` while a next key waits for the control's
    /// acknowledgement. A key older than `MAX_KEY_AGE_DAYS` gets a next key here.
    pub(crate) async fn beat(&self) -> Vec<NodeEvent> {
        let hb = self.heartbeat().await;
        let next = if hb.key_age_days >= MAX_KEY_AGE_DAYS && self.updater.in_charge() {
            pending_next(&self.dir, &self.node_name)
                .inspect_err(|e| eprintln!("yearly rotation: {e}"))
                .ok()
        } else {
            Identity::load(&self.dir, NEXT_STEM).ok()
        };
        let acked = lock(&self.acked).as_ref().map(|a| a.fingerprint());
        let mut out = vec![NodeEvent::Heartbeat(hb)];
        if let Some(fp) = next
            .map(|n| n.fingerprint())
            .filter(|fp| Some(fp) != acked.as_ref())
        {
            out.push(NodeEvent::Rotate { node_next_fp: fp });
        }
        out
    }

    /// Sets `gone` under the lock `rotate` writes under, so no rotation
    /// writes state after an unpair deleted it.
    pub(crate) fn set_gone(&self) {
        let _pin = lock(&self.control);
        self.gone.store(true, Ordering::SeqCst);
    }

    /// The control's `POST /node/v1/rotate`. An acknowledgement must name the
    /// next key on disk; nothing changes when it does not.
    pub(crate) fn rotate(&self, r: RotateRequest) -> Result<(), Fail> {
        let mut pin = lock(&self.control);
        if self.gone.load(Ordering::SeqCst) {
            return Err(Fail(
                StatusCode::GONE,
                "unpaired",
                "this node was unpaired".into(),
            ));
        }
        let failed = |e: String| Fail(StatusCode::INTERNAL_SERVER_ERROR, "rotate", e);
        let acked = match &r.node_next_fp {
            None => None,
            Some(fp) => Some(
                Identity::load(&self.dir, NEXT_STEM)
                    .ok()
                    .filter(|n| n.fingerprint() == *fp)
                    .ok_or_else(|| {
                        Fail(
                            StatusCode::CONFLICT,
                            "not_announced",
                            format!("{fp} is not this node's next key"),
                        )
                    })?,
            ),
        };
        if r.rotate_node {
            pending_next(&self.dir, &self.node_name).map_err(failed)?;
        }
        if let Some(fp) = r.control_next_fp {
            let mut next = pin.clone();
            next.control_next_fp = Some(fp);
            save_pin(&self.dir, &next).map_err(failed)?;
            self.pins.set(
                [next.control_fp.clone()]
                    .into_iter()
                    .chain(next.control_next_fp.clone()),
            );
            *pin = next;
        }
        if let Some(next) = acked {
            *lock(&self.acked) = Some(Arc::new(next));
            // Wakes only the tunnel up now: no permit is left for the next one.
            self.redial.notify_waiters();
        }
        Ok(())
    }

    /// The next key this node made itself, for a dial after the current key
    /// failed: the control may have promoted it already (a failed promote
    /// write, a crash before it, or a lost 101). Only `next.key` from the
    /// state directory, mode 0600 (`Identity::load`) and owned like `node.key`.
    fn own_next(&self, me: &Identity) -> Option<Arc<Identity>> {
        use std::os::unix::fs::MetadataExt;
        let uid = |f: &str| {
            std::fs::symlink_metadata(self.dir.join(f))
                .ok()
                .map(|m| m.uid())
        };
        let owned = uid("next.key").is_some() && uid("next.key") == uid("node.key");
        let next = Identity::load(&self.dir, NEXT_STEM).ok()?;
        (owned && next.fingerprint() != me.fingerprint()).then(|| Arc::new(next))
    }

    /// After a dial on `next` succeeded: it becomes `node.key`, and the old key is gone.
    fn promote(&self, next: &Identity) {
        let done = next
            .save(&self.dir, KEY_STEM)
            .map_err(|e| e.to_string())
            .and_then(|()| remove_next(&self.dir));
        if let Err(e) = done {
            // The control took the key; it stays in use until the daemon restarts.
            eprintln!("rotation: keeping the new key failed: {e}");
        }
        self.key_created
            .store(Identity::created_at(&self.dir, KEY_STEM), Ordering::Relaxed);
        *lock(&self.acked) = None;
    }

    /// After a handshake with the control's next key, that key is the only pin.
    fn control_seen(&self, fp: &Fingerprint) {
        let mut pin = lock(&self.control);
        if pin.control_next_fp.as_ref() != Some(fp) {
            return;
        }
        let mut next = pin.clone();
        next.control_fp = fp.clone();
        next.control_next_fp = None;
        match save_pin(&self.dir, &next) {
            Ok(()) => {
                self.pins.set([fp.clone()]);
                *pin = next;
            }
            Err(e) => eprintln!("control rotation: {e}"),
        }
    }
}

/// `d` scaled by a random factor in 0.8..1.2.
fn jitter(d: Duration) -> Duration {
    let r = getrandom::u32().map_or(0.5, |n| f64::from(n) / f64::from(u32::MAX));
    d.mul_f64(0.8 + 0.4 * r)
}

/// Runs until the process ends. The node's Manager adopts `desired.json` and
/// reconciles every `tick` whether or not the control answers, so services
/// keep running and crashed ones restart per their policy. Meanwhile it dials:
/// the wait starts at `backoff_min`, doubles per failed dial up to
/// `backoff_max`, and restarts after a tunnel that came up. A tunnel that ends
/// drops the control's leases.
/// What ended `run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The control unpaired this node.
    Unpaired,
    /// A new node took over and the calls that ran through this one have ended.
    Retired,
}

pub async fn run<H: Host + 'static>(
    cfg: RunCfg,
    host: Arc<PolicyHost<H>>,
    probe: Arc<dyn Probe>,
    clock: Arc<dyn Clock>,
) {
    run_to_end(cfg, host, probe, clock).await;
}

/// As `run`, and says what ended it.
pub async fn run_to_end<H: Host + 'static>(
    cfg: RunCfg,
    host: Arc<PolicyHost<H>>,
    probe: Arc<dyn Probe>,
    clock: Arc<dyn Clock>,
) -> End {
    let updater = cfg.updater.clone();
    let NodeState { dir, me, control } = cfg.state;
    let node = Arc::new(
        Node::load(
            host,
            control.node.clone(),
            control.fleet.clone(),
            dir.clone(),
            probe,
            clock,
            cfg.timing.clone(),
            cfg.poll,
            cfg.pull_timeout,
            cfg.drain,
        )
        .await
        .with_weights(cfg.weights),
    );
    updater.recover().await;
    if updater.proving() {
        updater.prove();
    }
    let clean = {
        let node = node.clone();
        let updater = updater.clone();
        async move {
            while let Some(s) = node.weights() {
                if !updater.in_charge() {
                    tokio::time::sleep(CLEAN_EVERY).await;
                    continue;
                }
                match s.clean(&node.wanted_models(), node.now()).await {
                    Ok(0) => {}
                    Ok(n) => eprintln!("models: {n} removed that nobody wanted for 14 days"),
                    Err(e) => eprintln!("models: {e}"),
                }
                tokio::time::sleep(CLEAN_EVERY).await;
            }
        }
    };
    let reconcile = {
        let node = node.clone();
        let updater = updater.clone();
        async move {
            loop {
                if updater.in_charge() {
                    node.tick().await;
                }
                tokio::time::sleep(cfg.tick).await;
            }
        }
    };
    let drain = {
        let node = node.clone();
        let updater = updater.clone();
        async move {
            loop {
                if updater.in_charge() {
                    node.end_old_ones().await;
                }
                tokio::time::sleep(cfg.poll).await;
            }
        }
    };
    let pins = Pins::new();
    pins.set(std::iter::once(control.control_fp.clone()).chain(control.control_next_fp.clone()));
    let mut me = Arc::new(me);
    let mut figures = Sampler::new(cfg.mount_roots.clone());
    if let Some(c) = cfg.containers {
        let only = (!cfg.tell_all_containers).then(|| control.fleet.to_string());
        figures = figures.with_containers(c, only);
    }
    let figures = Arc::new(figures);
    let ctx = Arc::new(Ctx {
        node: node.clone(),
        figures: figures.clone(),
        roots: cfg.mount_roots.clone(),
        every: cfg.heartbeat,
        seq: AtomicU64::new(0),
        key_created: Identity::created_at(&dir, KEY_STEM).into(),
        dir: dir.clone(),
        node_name: control.node.clone(),
        pins: pins.clone(),
        control: Mutex::new(control.clone()),
        acked: Mutex::new(None),
        redial: Notify::new(),
        unpaired: Notify::new(),
        gone: Default::default(),
        svc_timeout: cfg.svc_timeout,
        svc_max_body: cfg.svc_max_body,
        knows: Default::default(),
        updates: Default::default(),
        updater: updater.clone(),
    });
    let router = crate::routes::router(ctx.clone());
    let connect = async {
        let mut wait = cfg.backoff_min;
        // The last dial, on the current key, failed: try the pending next key.
        let mut try_next = false;
        loop {
            if !updater.in_charge() {
                // The charge was given up: a tunnel that ended took the calls through it with it, and this node dials no more,
                // or the control would take it for the node in charge.
                updater.retire.notify_one();
                std::future::pending::<()>().await;
            }
            let acked = lock(&ctx.acked).clone();
            let next = acked.or_else(|| try_next.then(|| ctx.own_next(&me)).flatten());
            let tls = client_config(next.as_ref().unwrap_or(&me), pins.clone(), ALPN_NODE);
            match dial(&control.control, tls, router.clone(), &Limits::default()).await {
                Ok(mut served) => {
                    let up = Instant::now();
                    eprintln!("connected to {}", control.control);
                    if let Some(next) = next {
                        ctx.promote(&next);
                        me = next;
                        eprintln!("rotated to {}", me.fingerprint());
                    }
                    ctx.control_seen(served.control_fp());
                    tokio::select! {
                        why = &mut served => eprintln!("tunnel ended: {why}"),
                        // A rotation was acknowledged: let the reply out, then redial.
                        () = ctx.redial.notified() => {
                            let _ = tokio::time::timeout(Duration::from_millis(200), &mut served).await;
                        }
                    }
                    node.drop_leases();
                    if up.elapsed() > cfg.backoff_min {
                        wait = cfg.backoff_min;
                    }
                }
                Err(e) => {
                    let why = match e.turned_away() {
                        true => {
                            ": it does not take this node's key. Was the node unpaired? Then its services run on without calls, and \
                             `archaic-deploy-node unpair --stop` ends them"
                        }
                        false => "",
                    };
                    eprintln!("cannot reach {}: {e}{why}", control.control);
                    if next.is_some() {
                        // Maybe the control did not keep the new key: dial on the
                        // old one and announce again.
                        *lock(&ctx.acked) = None;
                    }
                    try_next = next.is_none();
                }
            }
            tokio::time::sleep(jitter(wait)).await;
            wait = (wait * 2).min(cfg.backoff_max);
        }
    };
    let mut main =
        std::pin::pin!(async { tokio::join!(reconcile, connect, figures.run(), clean, drain) });
    tokio::select! {
        _ = &mut main => End::Unpaired,
        // The control unpaired this node: its pin is gone. Keep the tunnel up a moment
        // so the reply gets out, then end.
        () = ctx.unpaired.notified() => {
            let _ = tokio::time::timeout(Duration::from_millis(200), &mut main).await;
            End::Unpaired
        }
        // A new node has the charge and the calls through this one are done: closing `main` closes the tunnel.
        () = updater.retire.notified() => End::Retired,
    }
}

#[cfg(test)]
mod tests {
    use super::of_one_moment;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// `lists` are the answers one after the other; what stands is how many of them were given.
    async fn ask(lists: &[u8]) -> (u8, usize) {
        let asked = AtomicUsize::new(0);
        let count = &asked;
        let list = move || async move {
            let n = count.fetch_add(1, SeqCst);
            lists[n.min(lists.len() - 1)]
        };
        of_one_moment(list, || asked.load(SeqCst)).await
    }

    #[tokio::test]
    async fn what_stands_is_read_when_nothing_changes_around_it() {
        // nothing happens: listed twice, and read between the two
        assert_eq!(ask(&[7]).await, (7, 1));
        // something starts, or stops, between the first two lists
        assert_eq!(ask(&[0, 7]).await, (7, 2));
        assert_eq!(ask(&[0, 1, 7]).await, (7, 3));
        // it never comes to rest: the last list, and no more than four of them
        assert_eq!(ask(&[0, 1, 2, 3, 4, 5]).await, (3, 4));
    }
}
