//! A new node before it is in charge: it reads its state, sees the machine's containers and dials the control as a successor, so that
//! the control can see it work while the old node still serves. It does nothing else; it ends when the old node gave up the charge.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use archaic_deploy_core::Host;
use archaic_deploy_fleet::wire::{Heartbeat, NodeEvent, SUCCESSOR_HEADER, TOKEN_HEADER};
use archaic_deploy_fleet::{ALPN_NODE, Limits, Pins, client_config, dial};
use axum::Router;
use axum::extract::State;
use axum::http::HeaderValue;
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::StreamExt;
use tokio::time::MissedTickBehavior;

use crate::apply::DESIRED_FILE;
use crate::charge::Charge;
use crate::hardware::hardware;
use crate::owned::owned_containers;
use crate::state::NodeState;

struct Beat {
    host: Arc<dyn Host>,
    fleet: String,
    roots: Vec<PathBuf>,
    every: Duration,
    seq: AtomicU64,
    /// The proof the old node made for this handover, read from the state folder.
    token: String,
}

/// Dials the control as a standby successor until the charge is free and this node has it.
pub async fn standby(
    dir: &std::path::Path,
    host: Arc<dyn Host>,
    roots: Vec<PathBuf>,
    every: Duration,
    charge: &Charge,
    token: String,
) -> Result<(), String> {
    // as the node in charge reads it, and writing nothing
    let state = NodeState::load_with(dir, false)?;
    if let Ok(b) = std::fs::read(dir.join(DESIRED_FILE)) {
        serde_json::from_slice::<crate::Desired>(&b).map_err(|e| format!("{DESIRED_FILE}: {e}"))?;
    }
    let NodeState { me, control, .. } = state;
    let beat = Arc::new(Beat {
        host,
        fleet: control.fleet.to_string(),
        roots,
        every,
        seq: AtomicU64::new(0),
        token,
    });
    let router = Router::new()
        .route("/node/v1/events", get(events))
        .layer(axum::middleware::map_response(
            archaic_deploy_agent::server::say_version,
        ))
        .with_state(beat);
    let pins = Pins::new();
    pins.set(std::iter::once(control.control_fp.clone()).chain(control.control_next_fp.clone()));
    let me = Arc::new(me);
    let connect = async {
        loop {
            let tls = client_config(&me, pins.clone(), ALPN_NODE);
            match dial(&control.control, tls, router.clone(), &Limits::default()).await {
                Ok(served) => {
                    eprintln!("standby: connected to {}", control.control);
                    eprintln!("standby: tunnel ended: {}", served.await);
                }
                Err(e) => eprintln!("standby: cannot reach {}: {e}", control.control),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    tokio::select! {
        r = charge.take() => r.map_err(|e| format!("charge.lock: {e}")),
        () = connect => unreachable!("the dial loop does not end"),
    }
}

async fn events(State(b): State<Arc<Beat>>) -> Response {
    let b2 = b.clone();
    let mut tick = tokio::time::interval(b.every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let beats = futures_util::stream::unfold((b, tick), |(b, mut tick)| async move {
        tick.tick().await;
        let hb = heartbeat(&b).await;
        Some((NodeEvent::Heartbeat(hb).sse(), (b, tick)))
    })
    .map(Ok::<_, Infallible>);
    let mut res = Sse::new(beats)
        .keep_alive(KeepAlive::default())
        .into_response();
    res.headers_mut()
        .insert(SUCCESSOR_HEADER, HeaderValue::from_static("standby"));
    if let Ok(t) = HeaderValue::from_str(&b2.token) {
        res.headers_mut().insert(TOKEN_HEADER, t);
    }
    res
}

async fn heartbeat(b: &Beat) -> Heartbeat {
    let gpus = b.host.gpus().await.unwrap_or_default();
    let containers = owned_containers(b.host.as_ref(), &b.fleet)
        .await
        .unwrap_or_else(|e| {
            eprintln!("containers: {e}");
            vec![]
        });
    let roots = b.roots.clone();
    let hardware = tokio::task::spawn_blocking(move || hardware(&roots, &gpus))
        .await
        .expect("hardware probe");
    Heartbeat {
        seq: b.seq.fetch_add(1, Ordering::Relaxed) + 1,
        at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        hardware,
        containers,
        statuses: vec![],
        desired_plan: None,
        key_age_days: 0,
        draining: vec![],
        update: None,
    }
}
