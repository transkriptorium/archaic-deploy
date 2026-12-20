//! The node's loop: dial the control, serve the node router over the tunnel,
//! heartbeat; when the tunnel ends, wait and dial again.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use archaic_deploy_core::{Clock, Host};
use archaic_deploy_fleet::wire::{Heartbeat, NodeEvent};
use archaic_deploy_fleet::{ALPN_NODE, Identity, Limits, Pins, client_config, dial};
use axum::Router;
use axum::extract::State;
use axum::response::sse::{KeepAlive, Sse};
use axum::routing::get;
use tokio::time::{Instant, MissedTickBehavior};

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
}

impl RunCfg {
    pub fn new(state: NodeState) -> RunCfg {
        RunCfg {
            state,
            heartbeat: Duration::from_secs(5),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            allow_registries: vec![],
            mount_roots: vec![],
        }
    }
}

struct Ctx {
    host: Arc<dyn Host>,
    clock: Arc<dyn Clock>,
    roots: Vec<PathBuf>,
    every: Duration,
    seq: AtomicU64,
    key_created: u64,
    fleet: String,
}

impl Ctx {
    async fn heartbeat(&self) -> Heartbeat {
        // A host that cannot answer reports nothing, and the beat still goes out.
        let gpus = self.host.gpus().await.unwrap_or_else(|e| {
            eprintln!("gpus: {e}");
            vec![]
        });
        let containers = owned_containers(self.host.as_ref(), &self.fleet)
            .await
            .unwrap_or_else(|e| {
                eprintln!("containers: {e}");
                vec![]
            });
        let roots = self.roots.clone();
        let hardware = tokio::task::spawn_blocking(move || hardware(&roots, &gpus))
            .await
            .expect("hardware probe");
        let now = self.clock.now();
        Heartbeat {
            seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            at: now,
            hardware,
            containers,
            statuses: vec![],
            desired_plan: None,
            key_age_days: (now.saturating_sub(self.key_created) / 86_400) as u32,
        }
    }
}

async fn events(State(ctx): State<Arc<Ctx>>) -> impl axum::response::IntoResponse {
    let mut tick = tokio::time::interval(ctx.every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let s = futures_util::stream::unfold((ctx, tick), |(ctx, mut tick)| async move {
        tick.tick().await;
        let ev = NodeEvent::Heartbeat(ctx.heartbeat().await).sse();
        Some((Ok::<_, std::convert::Infallible>(ev), (ctx, tick)))
    });
    Sse::new(s).keep_alive(KeepAlive::default())
}

/// `d` scaled by a random factor in 0.8..1.2.
fn jitter(d: Duration) -> Duration {
    let r = getrandom::u32().map_or(0.5, |n| f64::from(n) / f64::from(u32::MAX));
    d.mul_f64(0.8 + 0.4 * r)
}

/// Dials until the process ends. The wait starts at `backoff_min`, doubles per
/// failed dial up to `backoff_max`, and restarts after a tunnel that came up.
pub async fn run<H: Host + 'static>(cfg: RunCfg, host: Arc<PolicyHost<H>>, clock: Arc<dyn Clock>) {
    let host: Arc<dyn Host> = host;
    let NodeState { dir, me, control } = &cfg.state;
    let pins = Pins::new();
    pins.set(std::iter::once(control.control_fp.clone()).chain(control.control_next_fp.clone()));
    let tls = client_config(me, pins, ALPN_NODE);
    let ctx = Arc::new(Ctx {
        host,
        clock,
        roots: cfg.mount_roots.clone(),
        every: cfg.heartbeat,
        seq: AtomicU64::new(0),
        fleet: control.fleet.clone(),
        key_created: Identity::created_at(dir, KEY_STEM),
    });
    let router = Router::new()
        .route("/node/v1/events", get(events))
        .with_state(ctx);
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
                if up.elapsed() > cfg.backoff_min {
                    wait = cfg.backoff_min;
                }
            }
            Err(e) => eprintln!("cannot reach {}: {e}", control.control),
        }
        tokio::time::sleep(jitter(wait)).await;
        wait = (wait * 2).min(cfg.backoff_max);
    }
}
