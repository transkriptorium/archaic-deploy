use std::os::unix::fs::MetadataExt as _;
use std::sync::Arc;
use std::{
    net::SocketAddr,
    path::{Component, Path as FsPath, PathBuf},
};

use archaic_deploy_core::{
    BindAddr, CONTAINER_PORT, ContainerId, ContainerSpec, DeploymentName, Host, HostError,
    LABEL_DEPLOYMENT, LABEL_FLEET, LABEL_SPEC_HASH, Port, VERSION_HEADER, check_closed,
    deployment_in, is_digits,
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
    image_prefixes: Vec<String>,
    mount_roots: Vec<PathBuf>,
    /// The node's stricter rule: an image pinned by digest, publish on exactly 127.0.0.1
    /// only, only archaic-deploy labels, no symlink anywhere in a mount path,
    /// `mount_roots` read-only and writable mounts only in `rw_roots`.
    node: bool,
    /// Node only: a writable mount is exactly `<rw root>/<deployment>`, made by the node.
    rw_roots: Vec<PathBuf>,
}

/// Trees no node root may hold, sit in or contain: the kernel's, and Docker's
/// default data root, where every container's writable layer lives.
const OFF_LIMITS: [&str; 5] = ["/proc", "/sys", "/dev", "/run", "/var/lib/docker"];

/// Each root as a real path: absolute, existing, not `/`.
fn real_roots(roots: &[PathBuf], flag: &str) -> Result<Vec<PathBuf>, String> {
    roots
        .iter()
        .map(|r| {
            if !r.is_absolute() || r.parent().is_none() {
                return Err(format!("{flag} {} must be absolute and not /", r.display()));
            }
            // Real paths, so a symlink inside a root cannot lead out of it.
            let real = r
                .canonicalize()
                .map_err(|e| format!("{flag} {}: {e}", r.display()))?;
            if real.parent().is_none() {
                return Err(format!("{flag} {} resolves to /", r.display()));
            }
            Ok(real)
        })
        .collect()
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
        let mount_roots = real_roots(&mount_roots, "--allow-mount-root")?;
        Ok(Self {
            image_prefixes,
            mount_roots,
            node: false,
            rw_roots: vec![],
        })
    }

    /// A node's policy: images from exactly `registry` (`host[:port]`), pinned by
    /// digest; publish on loopback only; read-only mounts inside `ro_roots`,
    /// writable ones only as `<rw root>/<deployment>`. No root may hold another.
    pub fn for_node(
        registry: &str,
        ro_roots: Vec<PathBuf>,
        rw_roots: Vec<PathBuf>,
    ) -> Result<Self, String> {
        // Docker reads a first part without `.` or `:` (other than localhost)
        // as a Docker Hub user, and would send our credentials there.
        let (host, port) = registry.split_once(':').unwrap_or((registry, "80"));
        let host_ok = !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
            && (host.contains('.') || host == "localhost" || registry.contains(':'))
            && !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit());
        if !host_ok {
            return Err(format!(
                "--allow-registry {registry:?} must be a registry host[:port] with a . or a port, or localhost"
            ));
        }
        let mut p = Self::new(vec![format!("{registry}/")], ro_roots)?;
        p.rw_roots = real_roots(&rw_roots, "--allow-rw-root")?;
        let all: Vec<&PathBuf> = p.mount_roots.iter().chain(&p.rw_roots).collect();
        for (i, a) in all.iter().enumerate() {
            if let Some(b) = all[i + 1..]
                .iter()
                .find(|b| a.starts_with(b) || b.starts_with(a))
            {
                return Err(format!(
                    "mount roots {} and {} overlap",
                    a.display(),
                    b.display()
                ));
            }
        }
        p.node = true;
        OFF_LIMITS
            .iter()
            .try_fold(p, |p, o| p.keep_off(FsPath::new(o)))
    }

    /// True for a policy made by `for_node`.
    pub fn is_node(&self) -> bool {
        self.node
    }

    /// Refuses a root at, above or below `tree` (Docker's real data root, say).
    pub fn keep_off(self, tree: &FsPath) -> Result<Self, String> {
        let t = tree.canonicalize().unwrap_or_else(|_| tree.to_path_buf());
        match self
            .mount_roots
            .iter()
            .chain(&self.rw_roots)
            .find(|r| r.starts_with(&t) || t.starts_with(r))
        {
            Some(r) => Err(format!(
                "mount root {} overlaps {}",
                r.display(),
                t.display()
            )),
            None => Ok(self),
        }
    }

    /// Makes `<rw root>/<dep>` when `p` names it and it is missing; refuses a
    /// symlink or a non-directory there.
    fn own_rw_dir(
        &self,
        p: &FsPath,
        dep: &str,
        container: &str,
        made: &mut Vec<PathBuf>,
    ) -> Result<(), String> {
        // `<rw root>/<deployment>`, or in it the scratch folder of this one container
        let mut roots = self.rw_roots.iter().map(|r| r.join(dep));
        let Some(own) = roots.find(|own| p == own || is_scratch(p, own, container)) else {
            return Err(format!(
                "writable mount {} is not <rw root>/{dep}",
                p.display()
            ));
        };
        if p != own {
            self.own_rw_dir(&own, dep, container, made)?;
        }
        match std::fs::create_dir(p) {
            Ok(()) => {
                made.push(p.into());
                // nobody can give a folder of one container its owner beforehand: it has that of the deployment's
                if p != own
                    && let Ok(m) = std::fs::metadata(&own)
                    && let Err(e) = std::os::unix::fs::chown(p, Some(m.uid()), Some(m.gid()))
                {
                    eprintln!("{}: {e}", p.display());
                }
            }
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(format!("{}: {e}", p.display()));
            }
            Err(_) => {}
        }
        match std::fs::symlink_metadata(p) {
            Ok(md) if md.is_dir() => Ok(()),
            _ => Err(format!("{} is not a plain directory", p.display())),
        }
    }

    /// Removes the scratch folders of a container that is gone: `<rw root>/<deployment>/<digits>`, which only a scratch mount
    /// makes. A folder of the deployment itself is never touched.
    pub fn clear_scratch(&self, container: &str, dep: &str) {
        let digits = container.rsplit('-').next().unwrap_or_default();
        if deployment_in(container, dep).is_none() || !is_digits(digits) {
            return;
        }
        for root in &self.rw_roots {
            let at = root.join(dep).join(digits);
            // no link is followed
            if std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir())
                && let Err(e) = std::fs::remove_dir_all(&at)
            {
                eprintln!("{}: {e}", at.display());
            }
        }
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

    /// The plan was checked for this when it was read; whoever sends a spec could be another.
    fn check_walls(&self, spec: &ContainerSpec) -> Result<(), String> {
        let (port, args) = match (spec.closed, &spec.args[..]) {
            (Some(_), [port, args @ ..]) => (Some(port), args),
            (_, args) => (None, args),
        };
        check_closed(&spec.image, spec.closed, args, &spec.env, &spec.mounts)?;
        if spec.closed.is_none() {
            let label = spec.labels.get(LABEL_DEPLOYMENT);
            return match label.filter(|n| n.starts_with("glue-")) {
                Some(n) => Err(format!("{n} runs only `closed`")),
                None => Ok(()),
            };
        }
        let port_ok = port.is_some_and(|p| *p == CONTAINER_PORT.to_string())
            && spec.publish.is_some_and(|(_, _, c)| c == CONTAINER_PORT);
        match (self.node, spec.cpu_only, port_ok) {
            (false, ..) => Err(format!("{} is closed and starts only on a node", spec.name)),
            (_, false, _) => Err(format!("{} is closed and gets no card", spec.name)),
            (.., false) => Err(format!("{} is closed and has not its port", spec.name)),
            _ => Ok(()),
        }
    }

    /// The spec to run: the same, with every mount path replaced by the real path that was checked.
    /// A refused spec leaves no writable directory it made behind.
    pub fn check(&self, spec: &ContainerSpec) -> Result<ContainerSpec, String> {
        self.check_all(std::slice::from_ref(spec))
            .map(|mut v| v.remove(0))
    }

    /// `check` of every spec, all or nothing: one refusal removes every
    /// writable directory the others made.
    pub fn check_all(&self, specs: &[ContainerSpec]) -> Result<Vec<ContainerSpec>, String> {
        let mut made = vec![];
        let r: Result<Vec<_>, _> = specs
            .iter()
            .map(|s| self.check_making(s, &mut made))
            .collect();
        if r.is_err() {
            unmake(&made);
        }
        r
    }

    /// `check`, recording each writable directory it made in `made`, kept on
    /// refusal: a caller that refuses later removes them with `unmake`.
    pub fn check_making(
        &self,
        spec: &ContainerSpec,
        made: &mut Vec<PathBuf>,
    ) -> Result<ContainerSpec, String> {
        let mut spec = spec.clone();
        self.check_image(&spec.image)?;
        if !spec.labels.contains_key(LABEL_DEPLOYMENT) {
            return Err("the deployment label is required".into());
        }
        // the deployment, and the digits of what runs
        let label = &spec.labels[LABEL_DEPLOYMENT];
        let ok = DeploymentName::try_new(label.clone()).is_ok();
        let Some(dep) = deployment_in(&spec.name, label)
            .filter(|_| ok)
            .map(str::to_owned)
        else {
            return Err(format!(
                "container name {} is not allowed: the deployment label is {label}",
                spec.name
            ));
        };
        let ours = [LABEL_DEPLOYMENT, LABEL_FLEET, LABEL_SPEC_HASH];
        let mut other = spec.labels.keys().filter(|k| !ours.contains(&k.as_str()));
        if let Some(l) = other.next().filter(|_| self.node) {
            return Err(format!("label {l} is not allowed"));
        }
        self.check_walls(&spec)?;
        if let Some((ip, host_port, _)) = spec.publish {
            if BindAddr::new(ip).is_err() || (self.node && ip != std::net::Ipv4Addr::LOCALHOST) {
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
            if self.node && lexical && !m.read_only {
                self.own_rw_dir(p, &dep, &spec.name, made)?;
            }
            // A path that does not exist is refused; symlinks are resolved before any check.
            let real = if lexical { p.canonicalize().ok() } else { None };
            let socket = |p: &FsPath| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().contains("docker.sock"))
            };
            let inside = |r: &FsPath| {
                if !self.node {
                    self.mount_roots.iter().any(|root| r.starts_with(root))
                } else if m.read_only {
                    self.mount_roots.iter().any(|root| r.starts_with(root))
                } else {
                    self.rw_roots.iter().any(|root| {
                        let own = root.join(&dep);
                        r == own || is_scratch(r, &own, &spec.name)
                    })
                }
            };
            // On a node no component may be a symlink: what was checked is what Docker resolves.
            let ok = real.as_ref().is_some_and(|r| {
                !socket(p)
                    && !socket(r)
                    && inside(r)
                    && !r.to_string_lossy().contains([':', ','])
                    && (!self.node || r == p)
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
            // shortcut: on the agent only the final path is pinned; a swap of an intermediate
            // directory before docker's mount is not prevented. A node closes it: no container
            // can write above any mount source, and the node re-checks right before create.
            m.host_path = real.expect("checked above").to_string_lossy().into_owned();
        }
        Ok(spec)
    }
}

/// Whether one of its mounts is a scratch folder: what lies there is of a container that ended.
pub fn has_scratch(spec: &ContainerSpec) -> bool {
    let digits = spec.name.rsplit('-').next().unwrap_or_default();
    let of = |p: &str| FsPath::new(p).file_name().is_some_and(|n| n == digits);
    is_digits(digits) && spec.mounts.iter().any(|m| !m.read_only && of(&m.host_path))
}

/// Whether `p` is the scratch folder of this container in its deployment's folder: called by the container's digits.
fn is_scratch(p: &FsPath, own: &FsPath, container: &str) -> bool {
    let digits = container.rsplit('-').next().unwrap_or_default();
    is_digits(digits) && p == own.join(digits)
}

/// Removes the directories a refused `check_making` made; only empty ones go,
/// and only these, never one that existed before (a running container may mount it).
pub fn unmake(made: &[PathBuf]) {
    for d in made.iter().rev() {
        let _ = std::fs::remove_dir(d);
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
            .route("/v1/takes", post(takes))
            .route("/v1/containers/{id}", get(state))
            .route("/v1/containers/{id}/stop", post(stop))
            .route("/v1/containers/{id}/logs", get(logs))
            .layer(middleware::from_fn_with_state(app.clone(), auth))
            .layer(middleware::map_response(say_version))
            .layer(DefaultBodyLimit::max(1 << 20));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(guarded)
        .with_state(app)
}

/// So that whoever asks knows what this program can do: see `VERSION_HEADER`.
pub async fn say_version<B>(mut r: axum::http::Response<B>) -> axum::http::Response<B> {
    let version = axum::http::HeaderValue::from_static(env!("CARGO_PKG_VERSION"));
    r.headers_mut().insert(VERSION_HEADER, version);
    r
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

/// Whether `start` would take it, and nothing more.
async fn takes(
    State(a): State<App>,
    Json(spec): Json<ContainerSpec>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let spec = a
        .policy
        .check(&spec)
        .map_err(|e| fail(StatusCode::FORBIDDEN, e))?;
    a.host
        .takes(&spec)
        .await
        .map(|()| StatusCode::NO_CONTENT)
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
