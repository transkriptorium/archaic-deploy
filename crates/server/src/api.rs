//! The operator API. Every route needs the bearer key; errors are `{"error", "code"}` JSON.

use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_core::{
    Deployment, DeploymentName, HostError, Manager, ManagerError, Need, NeedError,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State, rejection::QueryRejection},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use subtle::ConstantTimeEq;

#[derive(Clone)]
struct App {
    manager: Arc<Manager>,
    key: Arc<str>,
}

/// Stable machine-readable `code`, human `error`.
struct ApiError(StatusCode, &'static str, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.2, "code": self.1}))).into_response()
    }
}

impl From<ManagerError> for ApiError {
    fn from(e: ManagerError) -> Self {
        let (s, c) = match &e {
            ManagerError::UnknownDeployment(_) => (StatusCode::NOT_FOUND, "unknown_deployment"),
            ManagerError::UnknownHost(_) => (StatusCode::UNPROCESSABLE_ENTITY, "unknown_host"),
            ManagerError::Config(_) | ManagerError::Apply(_) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "config")
            }
            ManagerError::Fit(_) => (StatusCode::CONFLICT, "fit_refused"),
            ManagerError::BadState(..) => (StatusCode::CONFLICT, "bad_state"),
            ManagerError::Host(HostError::Unreachable(_)) => {
                (StatusCode::BAD_GATEWAY, "host_unreachable")
            }
            ManagerError::Host(HostError::Refused(_)) => (StatusCode::CONFLICT, "host_refused"),
            ManagerError::Host(HostError::Other(_)) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "host_error")
            }
        };
        Self(s, c, e.to_string())
    }
}

impl From<NeedError> for ApiError {
    fn from(e: NeedError) -> Self {
        let (s, c) = match &e {
            NeedError::NoDeployment(_) => (StatusCode::CONFLICT, "no_deployment"),
            NeedError::Mismatch { .. } => (StatusCode::CONFLICT, "mismatch"),
            NeedError::NotReady { .. } => (StatusCode::CONFLICT, "not_ready"),
            NeedError::Failed { .. } => (StatusCode::CONFLICT, "failed"),
            NeedError::Timeout { .. } => (StatusCode::GATEWAY_TIMEOUT, "timeout"),
            NeedError::Manager(_) => (StatusCode::INTERNAL_SERVER_ERROR, "manager"),
        };
        Self(s, c, e.to_string())
    }
}

fn bad_request(msg: String) -> ApiError {
    ApiError(StatusCode::UNPROCESSABLE_ENTITY, "bad_request", msg)
}

fn json_body<T: DeserializeOwned>(b: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(b).map_err(|e| bad_request(e.to_string()))
}

/// A name that cannot be a `DeploymentName` cannot be deployed either.
fn name(raw: String) -> Result<DeploymentName, ApiError> {
    DeploymentName::try_new(raw.as_str()).map_err(|_| {
        ApiError(
            StatusCode::NOT_FOUND,
            "unknown_deployment",
            format!("unknown deployment {raw}"),
        )
    })
}

async fn auth(State(app): State<App>, req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map_or("", |(_, key)| key);
    // Unequal lengths compare false without looking at the bytes; only the length leaks.
    if bool::from(given.as_bytes().ct_eq(app.key.as_bytes())) {
        next.run(req).await
    } else {
        ApiError(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or wrong bearer key".into(),
        )
        .into_response()
    }
}

type Reply<T> = Result<T, ApiError>;

async fn list(State(a): State<App>) -> Json<Vec<archaic_deploy_core::Status>> {
    Json(a.manager.statuses())
}

async fn create(State(a): State<App>, body: Bytes) -> Reply<(StatusCode, Json<serde_json::Value>)> {
    let d: Deployment = json_body(&body)?;
    let st = a.manager.deploy(d).await?;
    Ok((StatusCode::CREATED, Json(json!(st))))
}

async fn status(
    State(a): State<App>,
    Path(n): Path<String>,
) -> Reply<Json<archaic_deploy_core::Status>> {
    let n = name(n)?;
    a.manager
        .status(&n)
        .map(Json)
        .ok_or_else(|| ManagerError::UnknownDeployment(n).into())
}

async fn start(
    State(a): State<App>,
    Path(n): Path<String>,
) -> Reply<Json<archaic_deploy_core::Status>> {
    Ok(Json(a.manager.start(&name(n)?).await?))
}

async fn stop(
    State(a): State<App>,
    Path(n): Path<String>,
) -> Reply<Json<archaic_deploy_core::Status>> {
    Ok(Json(a.manager.stop(&name(n)?).await?))
}

#[derive(Deserialize)]
struct LogQuery {
    tail: Option<usize>,
}

async fn logs(
    State(a): State<App>,
    Path(n): Path<String>,
    q: Result<Query<LogQuery>, QueryRejection>,
) -> Reply<Response> {
    let Query(q) =
        q.map_err(|e| ApiError(StatusCode::BAD_REQUEST, "bad_request", e.to_string()))?;
    let tail = q.tail.unwrap_or(100).min(10_000);
    let lines = a.manager.logs(&name(n)?, tail).await?;
    Ok((
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        lines.join("\n"),
    )
        .into_response())
}

#[derive(Deserialize)]
struct Resolve {
    #[serde(flatten)]
    need: Need,
    #[serde(default)]
    wait_secs: u64,
}

/// Starts an `on_demand` match and waits up to `wait_secs` (at most 30 minutes). Touches, never leases.
async fn resolve(State(a): State<App>, body: Bytes) -> Reply<Json<serde_json::Value>> {
    let r: Resolve = json_body(&body)?;
    let wait = Duration::from_secs(r.wait_secs.min(1800));
    let ep = a.manager.ensure(&r.need, wait).await?;
    Ok(Json(json!({"name": ep.name, "url": ep.url})))
}

/// Bearer key on every route. The caller must have checked that `key` is not empty.
pub fn router(manager: Arc<Manager>, key: String) -> Router {
    let app = App {
        manager,
        key: key.into(),
    };
    Router::new()
        .route("/v1/deployments", get(list).post(create))
        .route("/v1/deployments/{name}", get(status))
        .route("/v1/deployments/{name}/start", post(start))
        .route("/v1/deployments/{name}/stop", post(stop))
        .route("/v1/deployments/{name}/logs", get(logs))
        .route("/v1/needs/resolve", post(resolve))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        .with_state(app)
}
