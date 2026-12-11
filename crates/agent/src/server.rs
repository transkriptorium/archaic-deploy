use std::net::SocketAddr;
use std::sync::Arc;

use archaic_deploy_core::{BindAddr, ContainerId, ContainerSpec, Host, HostError, Port};
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use subtle::ConstantTimeEq;

use crate::wire::{ErrorBody, LogsResponse, StartResponse, StateResponse};

#[derive(Clone)]
struct App {
    host: Arc<dyn Host>,
    key: Arc<str>,
}

type Reply<T> = Result<Json<T>, (StatusCode, Json<ErrorBody>)>;

fn fail(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<ErrorBody>) {
    (status, Json(ErrorBody { error: msg.into() }))
}

fn host_fail(e: HostError) -> (StatusCode, Json<ErrorBody>) {
    let status = match e {
        HostError::Unreachable(_) => StatusCode::BAD_GATEWAY,
        HostError::Refused(_) => StatusCode::CONFLICT,
        HostError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    fail(status, e.to_string())
}

async fn auth(State(app): State<App>, req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    // Unequal lengths compare false without looking at the bytes; only the length leaks.
    if bool::from(given.as_bytes().ct_eq(app.key.as_bytes())) {
        next.run(req).await
    } else {
        fail(StatusCode::UNAUTHORIZED, "missing or wrong bearer key").into_response()
    }
}

/// Docker ids and names: what the runtime can hand out, nothing that could reach another route.
fn container_id(raw: String) -> Result<ContainerId, (StatusCode, Json<ErrorBody>)> {
    let ok = !raw.is_empty()
        && raw.len() <= 128
        && raw.starts_with(|c: char| c.is_ascii_alphanumeric())
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    if ok {
        Ok(ContainerId(raw))
    } else {
        Err(fail(StatusCode::BAD_REQUEST, "invalid container id"))
    }
}

#[derive(Deserialize)]
struct LogsQuery {
    tail: Option<usize>,
}

const MAX_TAIL: usize = 10_000;

pub fn router(host: Arc<dyn Host>, key: String) -> Router {
    let app = App {
        host,
        key: key.into(),
    };
    let guarded =
        Router::new()
            .route(
                "/v1/gpus",
                get(|State(a): State<App>| async move {
                    a.host.gpus().await.map(Json).map_err(host_fail)
                }),
            )
            .route("/v1/containers", get(list).post(start))
            .route("/v1/containers/{id}", get(state))
            .route("/v1/containers/{id}/stop", post(stop))
            .route("/v1/containers/{id}/logs", get(logs))
            .layer(middleware::from_fn_with_state(app.clone(), auth));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(guarded)
        .with_state(app)
}

async fn list(State(a): State<App>) -> Reply<Vec<archaic_deploy_core::ManagedContainer>> {
    a.host.list_managed().await.map(Json).map_err(host_fail)
}

async fn start(State(a): State<App>, Json(spec): Json<ContainerSpec>) -> Reply<StartResponse> {
    a.host
        .start(&spec)
        .await
        .map(|id| Json(StartResponse { id }))
        .map_err(host_fail)
}

async fn state(State(a): State<App>, Path(id): Path<String>) -> Reply<StateResponse> {
    let id = container_id(id)?;
    a.host
        .state(&id)
        .await
        .map(|state| Json(StateResponse { state }))
        .map_err(host_fail)
}

async fn stop(
    State(a): State<App>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let id = container_id(id)?;
    a.host
        .stop(&id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(host_fail)
}

async fn logs(
    State(a): State<App>,
    Path(id): Path<String>,
    Query(q): Query<LogsQuery>,
) -> Reply<LogsResponse> {
    let id = container_id(id)?;
    let tail = q.tail.unwrap_or(100).min(MAX_TAIL);
    a.host
        .logs(&id, tail)
        .await
        .map(|lines| Json(LogsResponse { lines }))
        .map_err(host_fail)
}

pub async fn serve(
    host: Arc<dyn Host>,
    key: String,
    bind: BindAddr,
    port: Port,
) -> std::io::Result<()> {
    if key.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "agent key is empty",
        ));
    }
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::new(bind.ip(), port.into_inner())).await?;
    axum::serve(listener, router(host, key)).await
}
