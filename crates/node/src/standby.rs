//! A new node before it is in charge: it reads its state, sees the machine's containers and dials the control as a successor, so that
//! the control can see it work while the old node still serves. It does nothing else; it ends when the old node gave up the charge.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use archaic_deploy_core::Host;
use archaic_deploy_fleet::wire::{
    ATTEMPT_HEADER, CONTAINER_HEADER, Heartbeat, IMAGE_HEADER, NodeEvent, SUCCESSOR_HEADER,
    TOKEN_HEADER,
};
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
    /// The attempt's name and the image that it asked for, from the same place.
    attempt: (String, String),
    container: String,
    /// The calls that this node is answering now: it keeps its tunnel until they are done.
    inflight: Arc<AtomicU32>,
}

/// Dials the control as a standby successor until the charge is free and this node has it.
#[allow(clippy::too_many_arguments)]
pub async fn standby(
    dir: &std::path::Path,
    host: Arc<dyn Host>,
    roots: Vec<PathBuf>,
    every: Duration,
    charge: &Charge,
    token: String,
    attempt: (String, String),
    container: String,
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
        attempt,
        container,
        inflight: Arc::default(),
    });
    let inflight = beat.inflight.clone();
    let router = Router::new()
        .route("/node/v1/events", get(events))
        // the calls that the control shares with this node before it has the charge: only the service's answer, nothing else
        .route("/svc/{deployment}", axum::routing::any(svc))
        .route("/svc/{deployment}/{*path}", axum::routing::any(svc))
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
    // When the charge is free and taken, the calls that this node is answering are finished first: the control gives it no new ones
    // once it asked the old node to hand over, and a tunnel that closed now would cut what is on its way.
    let taken = async {
        charge
            .take()
            .await
            .map_err(|e| format!("charge.lock: {e}"))?;
        for _ in 0..2400 {
            if inflight.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    };
    tokio::select! {
        r = taken => r,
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
    for (name, v) in [
        (TOKEN_HEADER, &b2.token),
        (ATTEMPT_HEADER, &b2.attempt.0),
        (IMAGE_HEADER, &b2.attempt.1),
        (CONTAINER_HEADER, &b2.container),
    ] {
        if let Ok(v) = HeaderValue::from_str(v) {
            res.headers_mut().insert(name, v);
        }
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

/// A call that the control gives to this node while the old one is still in charge. The service is found as the node in charge finds
/// it: a running container of this fleet that carries the deployment's label, published on loopback. Nothing is started or changed.
async fn svc(State(b): State<Arc<Beat>>, req: axum::extract::Request) -> Response {
    let (name, target) = match crate::svc::target_of(&req) {
        Ok(x) => x,
        Err(f) => return f.into_response(),
    };
    let all = crate::owned::owned_running(b.host.as_ref(), &b.fleet).await;
    let found = all.iter().flatten().find(|c| c.deployment == name);
    let Some(to) = found.and_then(crate::owned::reached_at) else {
        let why = format!("{name} is not running here");
        let fail = crate::routes::Fail(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "not_ready",
            why,
        );
        return fail.into_response();
    };
    let max = 1 << 30;
    let guard: Box<dyn Send> = Box::new(Counted::new(&b.inflight));
    let r = crate::svc::proxy(to, target, req, max, Duration::from_secs(600), Some(guard)).await;
    r.unwrap_or_else(IntoResponse::into_response)
}

/// One call that is being answered, until its answer has been read.
struct Counted(Arc<AtomicU32>);

impl Counted {
    fn new(n: &Arc<AtomicU32>) -> Counted {
        n.fetch_add(1, Ordering::SeqCst);
        Counted(n.clone())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
