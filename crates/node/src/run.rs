//! The node's loop: dial the control, serve the node router over the tunnel,
//! heartbeat; when the tunnel ends, wait and dial again.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use archaic_deploy_core::{Clock, Host, Probe, Timing};
use archaic_deploy_fleet::wire::Heartbeat;
use archaic_deploy_fleet::{ALPN_NODE, Identity, Limits, Pins, client_config, dial};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::apply::Node;
use crate::hardware::hardware;
use crate::owned::owned_containers;
use crate::policy::PolicyHost;
use crate::state::{KEY_STEM, NodeState};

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
}

impl RunCfg {
    pub fn new(state: NodeState) -> RunCfg {
        let timing = Timing::default();
        RunCfg {
            state,
            heartbeat: Duration::from_secs(5),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            allow_registries: vec![],
            mount_roots: vec![],
            tick: Duration::from_secs(timing.tick_secs),
            timing,
            poll: Duration::from_secs(2),
            pull_timeout: Duration::from_secs(30 * 60),
            svc_timeout: Duration::from_secs(10 * 60),
            svc_max_body: 1 << 30,
        }
    }
}

pub(crate) struct Ctx {
    pub(crate) node: Arc<Node>,
    roots: Vec<PathBuf>,
    pub(crate) every: Duration,
    seq: AtomicU64,
    key_created: u64,
    pub(crate) dir: PathBuf,
    pub(crate) unpaired: Notify,
    pub(crate) gone: std::sync::atomic::AtomicBool,
    pub(crate) svc_timeout: Duration,
    pub(crate) svc_max_body: usize,
}

impl Ctx {
    pub(crate) async fn heartbeat(&self) -> Heartbeat {
        let host = self.node.host();
        // A host that cannot answer reports nothing, and the beat still goes out.
        let gpus = host.gpus().await.unwrap_or_else(|e| {
            eprintln!("gpus: {e}");
            vec![]
        });
        let containers = owned_containers(host.as_ref(), self.node.fleet())
            .await
            .unwrap_or_else(|e| {
                eprintln!("containers: {e}");
                vec![]
            });
        let roots = self.roots.clone();
        let hardware = tokio::task::spawn_blocking(move || hardware(&roots, &gpus))
            .await
            .expect("hardware probe");
        let now = self.node.now();
        Heartbeat {
            seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            at: now,
            hardware,
            containers,
            statuses: self.node.manager().statuses(),
            desired_plan: self.node.desired_plan(),
            key_age_days: (now.saturating_sub(self.key_created) / 86_400) as u32,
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
pub async fn run<H: Host + 'static>(
    cfg: RunCfg,
    host: Arc<PolicyHost<H>>,
    probe: Arc<dyn Probe>,
    clock: Arc<dyn Clock>,
) {
    let NodeState { dir, me, control } = &cfg.state;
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
        )
        .await,
    );
    let reconcile = {
        let node = node.clone();
        async move {
            loop {
                node.tick().await;
                tokio::time::sleep(cfg.tick).await;
            }
        }
    };
    let pins = Pins::new();
    pins.set(std::iter::once(control.control_fp.clone()).chain(control.control_next_fp.clone()));
    let tls = client_config(me, pins, ALPN_NODE);
    let ctx = Arc::new(Ctx {
        node: node.clone(),
        roots: cfg.mount_roots.clone(),
        every: cfg.heartbeat,
        seq: AtomicU64::new(0),
        key_created: Identity::created_at(dir, KEY_STEM),
        dir: dir.clone(),
        unpaired: Notify::new(),
        gone: Default::default(),
        svc_timeout: cfg.svc_timeout,
        svc_max_body: cfg.svc_max_body,
    });
    let router = crate::routes::router(ctx.clone());
    let connect = async {
        let mut wait = cfg.backoff_min;
        loop {
            match dial(
                &control.control,
                tls.clone(),
                router.clone(),
                &Limits::default(),
            )
            .await
            {
                Ok(served) => {
                    let up = Instant::now();
                    eprintln!("connected to {}", control.control);
                    if let Err(e) = served.await {
                        eprintln!("tunnel ended: {e}");
                    }
                    node.drop_leases();
                    if up.elapsed() > cfg.backoff_min {
                        wait = cfg.backoff_min;
                    }
                }
                Err(e) => eprintln!("cannot reach {}: {e}", control.control),
            }
            tokio::time::sleep(jitter(wait)).await;
            wait = (wait * 2).min(cfg.backoff_max);
        }
    };
    let mut main = std::pin::pin!(async { tokio::join!(reconcile, connect) });
    tokio::select! {
        _ = &mut main => {}
        // The control unpaired this node: its pin is gone. Keep the tunnel up a moment
        // so the reply gets out, then end.
        () = ctx.unpaired.notified() => {
            let _ = tokio::time::timeout(Duration::from_millis(200), &mut main).await;
        }
    }
}
