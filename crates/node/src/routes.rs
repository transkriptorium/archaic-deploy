//! The node API the control calls inside the tunnel. Nothing here listens on
//! a socket of its own: `run` serves this router only over the paired tunnel.

use std::convert::Infallible;
use std::sync::Arc;

use archaic_deploy_catalogue::{Announce, Missing, Put, Store, StoreError, Weights};
use archaic_deploy_core::{DeploymentName, Figures, HostError, ManagerError, Status};
use archaic_deploy_fleet::wire::{
    HandoverRequest, Leases, NodeApply, RotateRequest, SUCCESSOR_HEADER, UPDATES_HEADER,
    UpdateCommand,
};
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::MissedTickBehavior;

use crate::apply::{Kept, Refusal};
use crate::run::Ctx;

/// As the agent: a larger tail is cut to this.
const MAX_TAIL: usize = 10_000;

#[derive(Debug)]
pub(crate) struct Fail(
    pub(crate) StatusCode,
    pub(crate) &'static str,
    pub(crate) String,
);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.2, "code": self.1}))).into_response()
    }
}

fn busy() -> Fail {
    Fail(
        StatusCode::CONFLICT,
        "applying",
        "a plan phase is running, or the start or stop of a service".into(),
    )
}

impl From<ManagerError> for Fail {
    fn from(e: ManagerError) -> Self {
        let (s, c) = match &e {
            ManagerError::UnknownDeployment(_) => (StatusCode::NOT_FOUND, "unknown_deployment"),
            ManagerError::BadState(..) | ManagerError::Fit(_) => {
                (StatusCode::CONFLICT, "bad_state")
            }
            ManagerError::Host(HostError::Refused(_)) => (StatusCode::FORBIDDEN, "refused"),
            ManagerError::Host(HostError::Unreachable(_)) => {
                (StatusCode::BAD_GATEWAY, "host_unreachable")
            }
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "host_error"),
        };
        Self(s, c, e.to_string())
    }
}

fn name(raw: String) -> Result<DeploymentName, Fail> {
    DeploymentName::try_new(raw.as_str()).map_err(|_| {
        Fail(
            StatusCode::NOT_FOUND,
            "unknown_deployment",
            format!("unknown deployment {raw}"),
        )
    })
}

pub(crate) fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/node/v1/events", get(events))
        .route("/node/v1/figures", get(figures))
        .route("/node/v1/desired", put(desired))
        .route("/node/v1/leases", put(leases))
        .route("/node/v1/deployments/{name}", delete(forget))
        .route("/node/v1/deployments/{name}/start", post(start))
        .route("/node/v1/deployments/{name}/stop", post(stop))
        .route("/node/v1/deployments/{name}/logs", get(logs))
        .route("/node/v1/weights", get(weights))
        .route(
            "/node/v1/weights/{digest}",
            // a model of 10,000 files
            put(announce).layer(DefaultBodyLimit::max(16 << 20)),
        )
        .route("/node/v1/weights/{digest}/part", put(part))
        .route("/node/v1/unpair", post(unpair))
        .route("/node/v1/rotate", post(rotate))
        .route("/node/v1/update", post(update))
        .route("/node/v1/handover", post(handover))
        .route("/node/v1/go", post(go))
        .route("/node/v1/abort", post(abort))
        .route("/svc/{deployment}", any(crate::svc::svc))
        .route("/svc/{deployment}/{*path}", any(crate::svc::svc))
        .layer(axum::middleware::from_fn_with_state(ctx.clone(), gate))
        .layer(axum::middleware::map_response(
            archaic_deploy_agent::server::say_version,
        ))
        .with_state(ctx)
}

/// A node that gave up its charge acts on nothing: it reads, and carries the calls that run through it.
async fn gate(
    State(ctx): State<Arc<Ctx>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path();
    let reads = req.method() == axum::http::Method::GET
        || path.starts_with("/svc/")
        || path == "/node/v1/leases";
    // the update's own calls go through at any time
    let own = matches!(
        path,
        "/node/v1/update" | "/node/v1/handover" | "/node/v1/go"
    );
    // while the pause is on nothing changes here but by the update itself
    if ctx.updater.paused() && !reads && !own {
        return Fail(
            StatusCode::CONFLICT,
            "updating",
            "this node is being updated; this works again in about a minute".into(),
        )
        .into_response();
    }
    if reads || ctx.updater.in_charge() {
        return next.run(req).await;
    }
    Fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "handing_over",
        "this node gave up its charge to a new node".into(),
    )
    .into_response()
}

/// The control asks this node to switch to a new image: see `Updater::begin`.
async fn update(
    State(ctx): State<Arc<Ctx>>,
    Json(c): Json<UpdateCommand>,
) -> Result<StatusCode, Fail> {
    ctx.updater.begin(&ctx, c).await?;
    Ok(StatusCode::ACCEPTED)
}

/// The control sends the new node away: it did not do what a node does while both answered calls.
async fn abort(
    State(ctx): State<Arc<Ctx>>,
    Json(a): Json<archaic_deploy_fleet::wire::AbortRequest>,
) -> Result<StatusCode, Fail> {
    ctx.updater.abort(a.why).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The control holds new work back: the pause may begin.
async fn go(State(ctx): State<Arc<Ctx>>) -> Result<StatusCode, Fail> {
    match ctx.updater.go() {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(Fail(
            StatusCode::CONFLICT,
            "no_update",
            "no update waits for the pause".into(),
        )),
    }
}

/// The control accepted the new node: this one gives up the charge.
async fn handover(
    State(ctx): State<Arc<Ctx>>,
    Json(h): Json<HandoverRequest>,
) -> Result<StatusCode, Fail> {
    ctx.updater.hand_over(&ctx, &h.token).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The control forgets this node: drop the pin, leave the containers, stop dialing.
async fn unpair(State(ctx): State<Arc<Ctx>>) -> Result<StatusCode, Fail> {
    // Not while a phase runs, and no phase after: nothing rewrites desired.json.
    let _g = ctx.node.hold().await.ok_or_else(busy)?;
    ctx.set_gone();
    crate::unpair(&ctx.dir, None)
        .await
        .map_err(|e| Fail(StatusCode::INTERNAL_SERVER_ERROR, "unpair", e))?;
    ctx.unpaired.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

/// Node rotation (start, acknowledge) and control rotation; see `RotateRequest`.
async fn rotate(
    State(ctx): State<Arc<Ctx>>,
    Json(r): Json<RotateRequest>,
) -> Result<StatusCode, Fail> {
    ctx.rotate(r)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Heartbeats on the interval, and each apply step as it happens.
async fn events(State(ctx): State<Arc<Ctx>>, headers: HeaderMap) -> Response {
    let version = headers.get(archaic_deploy_core::VERSION_HEADER);
    let knows = version.and_then(|v| v.to_str().ok()).is_some_and(|v| {
        let mut parts = v.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
        (parts.next(), parts.next()) >= (Some(0), Some(7))
    });
    ctx.knows.store(knows, std::sync::atomic::Ordering::Relaxed);
    let updates = headers.contains_key(UPDATES_HEADER);
    ctx.updates
        .store(updates, std::sync::atomic::Ordering::Relaxed);
    let rx = ctx.node.subscribe();
    let mut tick = tokio::time::interval(ctx.every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let proving = ctx.updater.proving();
    let beats = futures_util::stream::unfold((ctx, tick), |(ctx, mut tick)| async move {
        tick.tick().await;
        let evs = ctx.beat().await;
        Some((futures_util::stream::iter(evs), (ctx, tick)))
    })
    .flatten();
    let applies = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => return Some((ev, rx)),
                Err(RecvError::Lagged(n)) => eprintln!("events: {n} apply steps dropped"),
                Err(RecvError::Closed) => return None,
            }
        }
    });
    let s = futures_util::stream::select(beats, applies).map(|e| Ok::<_, Infallible>(e.sse()));
    let mut res = Sse::new(s).keep_alive(KeepAlive::default()).into_response();
    // the new node of an update that is not proven yet says so, so that the control keeps the old node's calls going
    if proving {
        res.headers_mut().insert(
            SUCCESSOR_HEADER,
            axum::http::HeaderValue::from_static("charge"),
        );
    }
    res
}

/// What the machine and its containers use, as last read. Apart from the heartbeat: a control that does not know a
/// field of that refuses it whole.
async fn figures(State(ctx): State<Arc<Ctx>>) -> Result<Json<Figures>, Fail> {
    let none = || {
        Fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "not_read",
            "nothing read yet".into(),
        )
    };
    ctx.figures.latest().map(Json).ok_or_else(none)
}

async fn desired(State(ctx): State<Arc<Ctx>>, Json(a): Json<NodeApply>) -> Response {
    if ctx.gone.load(std::sync::atomic::Ordering::SeqCst) {
        return Fail(
            StatusCode::GONE,
            "unpaired",
            "this node was unpaired".into(),
        )
        .into_response();
    }
    match ctx.node.desired(a).await {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(Refusal::Busy) => busy().into_response(),
        Err(Refusal::Refused(why)) => {
            Fail(StatusCode::UNPROCESSABLE_ENTITY, "refused", why).into_response()
        }
    }
}

fn store(ctx: &Ctx) -> Result<&Arc<Store>, Fail> {
    ctx.node.weights().ok_or_else(|| {
        Fail(
            StatusCode::NOT_FOUND,
            "no_model_root",
            "this node takes no models: it runs without --model-root".into(),
        )
    })
}

impl From<StoreError> for Fail {
    fn from(e: StoreError) -> Self {
        let (s, c) = match &e {
            StoreError::NoRoom { .. } | StoreError::OverLimit { .. } => {
                (StatusCode::INSUFFICIENT_STORAGE, "no_room")
            }
            StoreError::GoOnAt(_) => (StatusCode::CONFLICT, "go_on_at"),
            StoreError::NotBegun => (StatusCode::NOT_FOUND, "not_announced"),
            StoreError::Slow => (StatusCode::REQUEST_TIMEOUT, "too_slow"),
            StoreError::Wrong(_) => (StatusCode::UNPROCESSABLE_ENTITY, "wrong"),
            StoreError::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "disk"),
        };
        Self(s, c, e.to_string())
    }
}

async fn weights(State(ctx): State<Arc<Ctx>>) -> Result<Json<Weights>, Fail> {
    Ok(Json(store(&ctx)?.state()?))
}

/// What is still missing of a model; an empty list when it is all here.
async fn announce(
    State(ctx): State<Arc<Ctx>>,
    Path(digest): Path<String>,
    Json(a): Json<Announce>,
) -> Result<Json<Vec<Missing>>, Fail> {
    let (wanted, now) = (ctx.node.wanted_models(), ctx.node.now());
    let missing = store(&ctx)?.begin(&digest, &a.files, &wanted, now).await?;
    Ok(Json(missing))
}

#[derive(Deserialize)]
struct PartQuery {
    path: String,
    offset: u64,
}

/// The next bytes of one file, at most `MAX_PART`. The answer comes when they are on the disk, and for a file's last part when
/// the file was checked, which takes some seconds for each 10 GB.
async fn part(
    State(ctx): State<Arc<Ctx>>,
    Path(digest): Path<String>,
    Query(q): Query<PartQuery>,
    body: Body,
) -> Result<Json<Put>, Response> {
    let s = store(&ctx).map_err(IntoResponse::into_response)?;
    let r = s
        .put(
            &digest,
            &q.path,
            q.offset,
            body.into_data_stream(),
            ctx.node.now(),
        )
        .await;
    r.map(Json).map_err(|e| match e {
        StoreError::GoOnAt(have) => (
            StatusCode::CONFLICT,
            Json(json!({"error": e.to_string(), "code": "go_on_at", "have": have})),
        )
            .into_response(),
        e => Fail::from(e).into_response(),
    })
}

async fn leases(State(ctx): State<Arc<Ctx>>, Json(l): Json<Leases>) -> StatusCode {
    ctx.node.set_leases(&l);
    StatusCode::NO_CONTENT
}

/// Only for a service without a container: see `Node::forget`.
async fn forget(State(ctx): State<Arc<Ctx>>, Path(n): Path<String>) -> Result<StatusCode, Fail> {
    let n = name(n)?;
    match ctx.node.forget(&n).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(Kept::Busy) => Err(busy()),
        Err(Kept::Unknown) => Err(ManagerError::UnknownDeployment(n).into()),
        Err(Kept::Has(id)) => Err(Fail(
            StatusCode::CONFLICT,
            "has_container",
            format!("{n} has container {}: a plan stops it", id.0),
        )),
        Err(Kept::Host(e)) => Err(ManagerError::Host(e).into()),
        Err(Kept::NotWritten(e)) => Err(Fail(StatusCode::INTERNAL_SERVER_ERROR, "disk", e)),
    }
}

async fn start(State(ctx): State<Arc<Ctx>>, Path(n): Path<String>) -> Result<Json<Status>, Fail> {
    let n = name(n)?;
    Ok(Json(ctx.node.start(&n).await.ok_or_else(busy)??))
}

async fn stop(State(ctx): State<Arc<Ctx>>, Path(n): Path<String>) -> Result<Json<Status>, Fail> {
    let n = name(n)?;
    Ok(Json(ctx.node.stop(&n).await.ok_or_else(busy)??))
}

#[derive(Deserialize)]
struct LogQuery {
    tail: Option<usize>,
}

async fn logs(
    State(ctx): State<Arc<Ctx>>,
    Path(n): Path<String>,
    q: Result<Query<LogQuery>, QueryRejection>,
) -> Result<Response, Fail> {
    let Query(q) = q.map_err(|e| Fail(StatusCode::BAD_REQUEST, "bad_request", e.body_text()))?;
    let tail = q.tail.unwrap_or(100).min(MAX_TAIL);
    let lines = ctx.node.manager().logs(&name(n)?, tail).await?;
    Ok((
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        lines.join("\n"),
    )
        .into_response())
}
