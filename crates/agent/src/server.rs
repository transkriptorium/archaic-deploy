use std::sync::Arc;
use std::{
    net::SocketAddr,
    path::{Component, Path as FsPath, PathBuf},
};

use archaic_deploy_core::{
    BindAddr, ContainerId, ContainerSpec, DeploymentName, Host, HostError, LABEL_DEPLOYMENT, Port,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State, rejection::QueryRejection},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use subtle::ConstantTimeEq;

use crate::wire::{ErrorBody, ErrorCode, LogsResponse, StartResponse, StateResponse};

#[derive(Clone)]
struct App {
    host: Arc<dyn Host>,
    policy: Arc<AgentPolicy>,
    key: Arc<str>,
}

type Reply<T> = Result<Json<T>, (StatusCode, Json<ErrorBody>)>;

fn fail(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<ErrorBody>) {
    let code = match status {
        StatusCode::NOT_FOUND => ErrorCode::NotFound,
        StatusCode::FORBIDDEN => ErrorCode::Policy,
        _ => ErrorCode::Other,
    };
    (
        status,
        Json(ErrorBody {
            error: msg.into(),
            code,
        }),
    )
}

fn host_fail(e: HostError) -> (StatusCode, Json<ErrorBody>) {
    let status = match e {
        HostError::Unreachable(_) => StatusCode::BAD_GATEWAY,
        HostError::Refused(_) => StatusCode::CONFLICT,
        HostError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    fail(status, e.to_string())
}

/// The token of an `Authorization: Bearer <token>` header (scheme case-insensitive), or `""`.
/// Shared by the agent and the server.
pub fn bearer(headers: &axum::http::HeaderMap) -> &str {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map_or("", |(_, key)| key)
}

async fn auth(State(app): State<App>, req: Request, next: Next) -> Response {
    let given = bearer(req.headers());
    // Unequal lengths compare false without looking at the bytes; only the length leaks.
    if bool::from(given.as_bytes().ct_eq(app.key.as_bytes())) {
        next.run(req).await
    } else {
        fail(StatusCode::UNAUTHORIZED, "missing or wrong bearer key").into_response()
    }
}

/// Only containers this tool created are reachable; anything else is 404.
async fn managed(a: &App, raw: String) -> Result<ContainerId, (StatusCode, Json<ErrorBody>)> {
    let id = container_id(raw)?;
    let list = a.host.list_managed().await.map_err(host_fail)?;
    if list.iter().any(|c| c.id == id) {
        Ok(id)
    } else {
        Err(fail(StatusCode::NOT_FOUND, "no such managed container"))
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

/// What a key holder may run. The key is root-equivalent within this policy and no further.
#[derive(Debug, Clone)]
pub struct AgentPolicy {
    pub image_prefixes: Vec<String>,
    pub mount_roots: Vec<PathBuf>,
    /// The node's stricter rule: an image pinned by digest, publish on loopback only.
    pub node: bool,
}

impl AgentPolicy {
    /// At least one image prefix is required; mount roots must be absolute and not `/`.
    pub fn new(image_prefixes: Vec<String>, mount_roots: Vec<PathBuf>) -> Result<Self, String> {
        if image_prefixes.is_empty() || image_prefixes.iter().any(String::is_empty) {
            return Err("at least one non-empty --allow-image-prefix is required".into());
        }
        // A bare host would also match a look-alike host that merely starts with it.
        if let Some(p) = image_prefixes
            .iter()
            .find(|p| p.split_once('/').is_none_or(|(host, _)| host.is_empty()))
        {
            return Err(format!(
                "--allow-image-prefix {p} must be a host followed by a /, as in registry.example/archaic/deploy-"
            ));
        }
        if let Some(r) = mount_roots
            .iter()
            .find(|r| !r.is_absolute() || r.parent().is_none())
        {
            return Err(format!(
                "--allow-mount-root {} must be absolute and not /",
                r.display()
            ));
        }
        // Real paths, so a symlink inside a root cannot lead out of it.
        let mount_roots = mount_roots
            .iter()
            .map(|r| {
                let real = r
                    .canonicalize()
                    .map_err(|e| format!("--allow-mount-root {}: {e}", r.display()))?;
                if real.parent().is_none() {
                    return Err(format!("--allow-mount-root {} resolves to /", r.display()));
                }
                Ok(real)
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            image_prefixes,
            mount_roots,
            node: false,
        })
    }

    /// A node's policy: images from exactly `registry` (`host[:port]`), pinned by
    /// digest; publish on loopback only; mounts inside `mount_roots`.
    pub fn for_node(registry: &str, mount_roots: Vec<PathBuf>) -> Result<Self, String> {
        let host_ok = !registry.is_empty()
            && registry
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c));
        if !host_ok {
            return Err(format!(
                "--allow-registry {registry:?} must be a registry host[:port]"
            ));
        }
        let mut p = Self::new(vec![format!("{registry}/")], mount_roots)?;
        p.node = true;
        Ok(p)
    }

    /// The image alone: an allowed prefix and, on a node, `@sha256:` and 64
    /// lowercase hex at the very end and nowhere else.
    pub fn check_image(&self, image: &str) -> Result<(), String> {
        let prefixed = self
            .image_prefixes
            .iter()
            .any(|p| image.starts_with(p.as_str()));
        let pinned = !self.node
            || image.split_once('@').is_some_and(|(_, d)| {
                d.strip_prefix("sha256:").is_some_and(|h| {
                    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                })
            });
        if prefixed && pinned {
            Ok(())
        } else {
            Err(format!("image {image} is not allowed"))
        }
    }

    /// The spec to run: the same, with every mount path replaced by the real path that was checked.
    pub fn check(&self, spec: &ContainerSpec) -> Result<ContainerSpec, String> {
        let mut spec = spec.clone();
        self.check_image(&spec.image)?;
        if !spec.labels.contains_key(LABEL_DEPLOYMENT) {
            return Err("the deployment label is required".into());
        }
        let name_ok = spec
            .name
            .strip_prefix("archaic-deploy-")
            .is_some_and(|n| DeploymentName::try_new(n).is_ok());
        if !name_ok {
            return Err(format!("container name {} is not allowed", spec.name));
        }
        if let Some((ip, host_port, _)) = spec.publish {
            if BindAddr::new(ip).is_err() || (self.node && !ip.is_loopback()) {
                return Err(format!("publishing on {ip} is not allowed"));
            }
            if Port::try_new(host_port).is_err() {
                return Err(format!("publishing port {host_port} is not allowed"));
            }
        }
        for m in &mut spec.mounts {
            let p = FsPath::new(&m.host_path);
            let lexical = p.is_absolute()
                && p.components()
                    .all(|c| !matches!(c, Component::ParentDir | Component::CurDir));
            // A path that does not exist is refused; symlinks are resolved before any check.
            let real = if lexical { p.canonicalize().ok() } else { None };
            let socket = |p: &FsPath| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().contains("docker.sock"))
            };
            let ok = real.as_ref().is_some_and(|r| {
                !socket(p) && !socket(r) && self.mount_roots.iter().any(|root| r.starts_with(root))
            });
            if !ok {
                return Err(format!("mount of {} is not allowed", m.host_path));
            }
            let c = FsPath::new(&m.container_path);
            if !c.is_absolute()
                || m.container_path.contains([':', ','])
                || c.components().any(|c| matches!(c, Component::ParentDir))
            {
                return Err(format!(
                    "container path {} is not allowed",
                    m.container_path
                ));
            }
            // shortcut: only the final path is pinned; a swap of an intermediate directory
            // between this check and docker's mount is not prevented. Upgrade by mounting from an fd or a root-owned tree.
            m.host_path = real.expect("checked above").to_string_lossy().into_owned();
        }
        Ok(spec)
    }
}

#[derive(Deserialize)]
struct LogsQuery {
    tail: Option<usize>,
}

const MAX_TAIL: usize = 10_000;

pub fn router(host: Arc<dyn Host>, key: String, policy: AgentPolicy) -> Router {
    let app = App {
        host,
        policy: Arc::new(policy),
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
            .layer(middleware::from_fn_with_state(app.clone(), auth))
            .layer(DefaultBodyLimit::max(1 << 20));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(guarded)
        .with_state(app)
}

async fn list(State(a): State<App>) -> Reply<Vec<archaic_deploy_core::ManagedContainer>> {
    a.host.list_managed().await.map(Json).map_err(host_fail)
}

async fn start(State(a): State<App>, Json(spec): Json<ContainerSpec>) -> Reply<StartResponse> {
    let spec = a
        .policy
        .check(&spec)
        .map_err(|e| fail(StatusCode::FORBIDDEN, e))?;
    a.host
        .start(&spec)
        .await
        .map(|id| Json(StartResponse { id }))
        .map_err(host_fail)
}

async fn state(State(a): State<App>, Path(id): Path<String>) -> Reply<StateResponse> {
    let id = managed(&a, id).await?;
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
    let id = managed(&a, id).await?;
    a.host
        .stop(&id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(host_fail)
}

async fn logs(
    State(a): State<App>,
    Path(id): Path<String>,
    q: Result<Query<LogsQuery>, QueryRejection>,
) -> Reply<LogsResponse> {
    let Query(q) = q.map_err(|e| fail(StatusCode::BAD_REQUEST, e.body_text()))?;
    let id = managed(&a, id).await?;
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
    policy: AgentPolicy,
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
    axum::serve(listener, router(host, key, policy)).await
}

/// The key, trimmed; refuses a file that group or others can read.
pub fn read_key_file(path: &FsPath) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let err = |e: std::io::Error| format!("key file {}: {e}", path.display());
    let mode = std::fs::metadata(path).map_err(err)?.permissions().mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "key file {} is readable by group or others (mode {:o}); chmod 600 it",
            path.display(),
            mode & 0o777
        ));
    }
    Ok(std::fs::read_to_string(path)
        .map_err(err)?
        .trim()
        .to_string())
}
