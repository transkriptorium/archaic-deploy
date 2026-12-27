//! Docker access for archaic-deploy.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

use archaic_deploy_core::{
    CONTAINER_PORT, ContainerFigures, ContainerId, ContainerReading, ContainerRuntime,
    ContainerSpec, ContainerState, DeploymentName, HostError, LABEL_DEPLOYMENT, LABEL_FLEET,
    ManagedContainer, PublishedPort, ReadContainers,
};
use async_trait::async_trait;
use bollard::{
    Docker,
    auth::DockerCredentials,
    errors::Error,
    models::{
        ContainerCreateBody, ContainerStateStatusEnum, ContainerSummary, ContainerSummaryStateEnum,
        ContainerUpdateBody, DeviceRequest, HostConfig, NetworkCreateRequest, PortBinding,
        RestartPolicy, RestartPolicyNameEnum,
    },
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, ListContainersOptionsBuilder,
        LogsOptionsBuilder, RemoveContainerOptionsBuilder, StatsOptionsBuilder,
        StopContainerOptionsBuilder,
    },
};
use futures_util::StreamExt;

/// How a container ended, by the words of Docker's list: `Exited (137) 2 seconds ago`. One that was only made has not run: that is no
/// clean end either.
fn ended(status: Option<&str>) -> ContainerState {
    let code = status.and_then(|s| s.strip_prefix("Exited (")?.split(')').next()?.parse().ok());
    ContainerState::Exited {
        code: code.unwrap_or(-1),
    }
}

pub struct DockerRuntime {
    /// See `declared`.
    declared: Mutex<HashMap<ContainerId, (u16, Option<IpAddr>)>>,
    docker: Docker,
    /// A bridge network every started container joins, created on first use
    /// with inter-container traffic off.
    network: Option<String>,
    /// The networks that are there and as they must be.
    ready: Mutex<Vec<String>>,
    auth: Option<DockerCredentials>,
}

/// What a container was made with.
#[derive(Default)]
struct Made {
    /// The port it was to publish, and where.
    published: Option<(u16, Option<IpAddr>)>,
    /// On the network without a way out: where it answers, as nothing is published there.
    address: Option<SocketAddr>,
}

const ICC: &str = "com.docker.network.bridge.enable_icc";

/// Beside the usual network, for what must have no way out.
fn closed_network(usual: &str) -> String {
    format!("{usual}-closed")
}

fn host_err(e: Error) -> HostError {
    match e {
        Error::DockerResponseServerError {
            status_code,
            message,
        } => HostError::Refused(format!("docker {status_code}: {message}")),
        Error::HyperResponseError { .. }
        | Error::IOError { .. }
        | Error::RequestTimeoutError
        | Error::HttpClientError { .. } => HostError::Unreachable(e.to_string()),
        e => HostError::Other(e.to_string()),
    }
}

/// The longest one container, or their list, may take to be read.
const ONE_WAIT: Duration = Duration::from_secs(3);
/// The list says what runs without waiting for any container, so this long means that Docker itself is stuck. Shorter than what
/// callers wait, so that they hear of it.
const LIST_WAIT: Duration = Duration::from_secs(10);
/// Containers read at once.
const AT_ONCE: usize = 8;

fn published(p: &bollard::models::PortSummary) -> Option<PublishedPort> {
    Some(PublishedPort {
        ip: p.ip.as_deref().and_then(|ip| ip.parse().ok()),
        port: p.public_port?,
        protocol: p.typ.map(|t| t.to_string()).unwrap_or_default(),
    })
}

/// Unix seconds of Docker's UTC time, `2026-01-31T12:00:00.123Z`; its "never" is before 1970.
fn unix(at: &str) -> Option<u64> {
    let n = |from: usize, to: usize| at.get(from..to)?.parse::<i64>().ok();
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    // the year from March on, so that the leap day is its last
    let (y, m) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468;
    let secs = n(11, 13)? * 3_600 + n(14, 16)? * 60 + n(17, 19)?;
    u64::try_from(days * 86_400 + secs).ok()
}

fn is_404(e: &Error) -> bool {
    matches!(
        e,
        Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

impl DockerRuntime {
    pub fn connect_local() -> Result<Self, HostError> {
        let docker = Docker::connect_with_local_defaults().map_err(host_err)?;
        Ok(Self::over(docker))
    }

    pub fn connect_http(addr: &str) -> Result<Self, HostError> {
        let docker =
            Docker::connect_with_http(addr, 120, bollard::API_DEFAULT_VERSION).map_err(host_err)?;
        Ok(Self::over(docker))
    }

    fn over(docker: Docker) -> Self {
        Self {
            declared: Mutex::default(),
            docker,
            network: None,
            ready: Mutex::default(),
            auth: None,
        }
    }

    /// Where the daemon keeps images and every container's writable layer.
    pub async fn data_root(&self) -> Result<std::path::PathBuf, HostError> {
        let info = self.docker.info().await.map_err(host_err)?;
        info.docker_root_dir
            .map(Into::into)
            .ok_or_else(|| HostError::Other("docker info names no DockerRootDir".into()))
    }

    pub fn with_network(mut self, name: impl Into<String>) -> Self {
        self.network = Some(name.into());
        self
    }

    /// Credentials sent with every pull.
    pub fn with_auth(mut self, username: &str, password: &str) -> Self {
        self.auth = Some(DockerCredentials {
            username: Some(username.into()),
            password: Some(password.into()),
            ..Default::default()
        });
        self
    }

    /// Creates the network if missing; refuses one that exists with
    /// inter-container traffic on, since it would not isolate anything, or one
    /// that leads out and must not.
    async fn ensure_network(&self, name: &str, internal: bool) -> Result<(), HostError> {
        let ready = || self.ready.lock().unwrap_or_else(|e| e.into_inner());
        if ready().iter().any(|n| n == name) {
            return Ok(());
        }
        let found = match self.docker.inspect_network(name, None).await {
            Err(e) if is_404(&e) => {
                let req = NetworkCreateRequest {
                    name: name.into(),
                    driver: Some("bridge".into()),
                    options: Some(HashMap::from([(ICC.to_string(), "false".to_string())])),
                    internal: internal.then_some(true),
                    ..Default::default()
                };
                match self.docker.create_network(req).await {
                    Ok(_) => None,
                    // Someone created it meanwhile: check theirs like any existing one.
                    Err(Error::DockerResponseServerError {
                        status_code: 409, ..
                    }) => Some(
                        self.docker
                            .inspect_network(name, None)
                            .await
                            .map_err(host_err)?,
                    ),
                    Err(e) => return Err(host_err(e)),
                }
            }
            r => Some(r.map_err(host_err)?),
        };
        if let Some(n) = found {
            if internal && n.internal != Some(true) {
                return Err(HostError::Refused(format!(
                    "network {name} exists and leads out"
                )));
            }
            let icc_off = n
                .options
                .is_some_and(|o| o.get(ICC).is_some_and(|v| v == "false"));
            if !icc_off {
                return Err(HostError::Refused(format!(
                    "network {name} exists without {ICC}=false"
                )));
            }
        }
        ready().push(name.into());
        Ok(())
    }

    /// A container's state, and what it was made with, whether it runs or not.
    async fn look(&self, id: &ContainerId) -> Result<(ContainerState, Made), HostError> {
        let r = match self.docker.inspect_container(&id.0, None).await {
            Err(e) if is_404(&e) => return Ok((ContainerState::Missing, Made::default())),
            r => r.map_err(host_err)?,
        };
        let s = r.state.unwrap_or_default();
        let state = if s.running.unwrap_or(false) {
            ContainerState::Running
        } else if s.status == Some(ContainerStateStatusEnum::CREATED) {
            // Never ran: not a clean exit. The core enum has no "starting".
            ContainerState::Exited { code: -1 }
        } else {
            ContainerState::Exited {
                code: s.exit_code.unwrap_or(0),
            }
        };
        let host = r.host_config.unwrap_or_default();
        let mut bound = host.port_bindings.into_iter().flatten();
        let mut made = Made {
            published: bound.find_map(|(_, b)| {
                let b = b?.into_iter().next()?;
                let ip = b.host_ip.as_deref().and_then(|s| s.parse().ok());
                Some((b.host_port?.parse().ok()?, ip))
            }),
            address: None,
        };
        let closed = self.network.as_deref().map(closed_network);
        if closed.is_some() && host.network_mode == closed {
            let nets = r.network_settings.and_then(|n| n.networks);
            let ip = nets.and_then(|mut n| n.remove(&closed?)?.ip_address?.parse().ok());
            made.address = ip.map(|ip| SocketAddr::new(ip, CONTAINER_PORT));
        }
        Ok((state, made))
    }

    /// The containers of deployments, or only those of `running_of` that run: the ones of other fleets don't come into it then.
    async fn listed(&self, running_of: Option<&str>) -> Result<Vec<ContainerSummary>, HostError> {
        let of = running_of.map(|f| format!("{LABEL_FLEET}={f}"));
        let labels = [LABEL_DEPLOYMENT.to_string()].into_iter().chain(of);
        let filters = HashMap::from([("label".to_string(), labels.collect::<Vec<_>>())]);
        let opts = ListContainersOptionsBuilder::new()
            .all(running_of.is_none())
            .filters(&filters)
            .build();
        let listed = tokio::time::timeout(LIST_WAIT, self.docker.list_containers(Some(opts)));
        listed
            .await
            .map_err(|_| {
                HostError::Unreachable(format!(
                    "Docker on this machine doesn't answer: no list of its containers within {} s",
                    LIST_WAIT.as_secs()
                ))
            })?
            .map_err(host_err)
    }

    /// `None`: not a deployment's. Docker holds a container while it makes or removes it, and an inspect of it waits so long, half a
    /// minute on a slow disk. So one that runs is told from the list alone, and any other one is waited for only a moment.
    async fn managed(&self, c: ContainerSummary) -> Result<Option<ManagedContainer>, HostError> {
        let labels: BTreeMap<String, String> = c.labels.unwrap_or_default().into_iter().collect();
        let label = labels.get(LABEL_DEPLOYMENT).cloned();
        let deployment = label.and_then(|l| DeploymentName::try_new(l).ok());
        let (Some(id), Some(deployment)) = (c.id, deployment) else {
            return Ok(None);
        };
        let id = ContainerId(id);
        let closed = self.network.as_deref().map(closed_network);
        let network = c.host_config.and_then(|h| h.network_mode);
        let walled = closed.is_some() && network == closed;
        let (state, made) = if c.state == Some(ContainerSummaryStateEnum::RUNNING) {
            let nets = c.network_settings.and_then(|n| n.networks);
            let ip = nets
                .filter(|_| walled)
                .and_then(|mut n| n.remove(&closed?)?.ip_address?.parse().ok());
            let made = Made {
                // nothing is published there, and only an inspect says what was declared; it never changes
                published: if walled {
                    self.declared(&id).await
                } else {
                    None
                },
                address: ip.map(|ip| SocketAddr::new(ip, CONTAINER_PORT)),
            };
            (ContainerState::Running, made)
        } else {
            match tokio::time::timeout(ONE_WAIT, self.look(&id)).await {
                Ok(r) => r?,
                Err(_) => (ended(c.status.as_deref()), Made::default()),
            }
        };
        let published = c.ports.as_ref().and_then(|p| {
            p.iter()
                .find_map(|p| Some((p.public_port?, p.ip.as_deref().and_then(|s| s.parse().ok()))))
        });
        // the list names no port of a container that does not run, or has no way out
        let published = published.or(made.published);
        let name = c.names.as_ref().and_then(|n| n.first());
        Ok(Some(ManagedContainer {
            name: name
                .map(|n| n.trim_start_matches('/').to_string())
                .unwrap_or_default(),
            id,
            deployment,
            state,
            labels,
            image: c.image.unwrap_or_default(),
            port: published.map(|p| p.0),
            port_ip: published.and_then(|p| p.1),
            address: made.address,
        }))
    }

    /// The port that a container was made to publish, asked once.
    async fn declared(&self, id: &ContainerId) -> Option<(u16, Option<IpAddr>)> {
        let known = || self.declared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = known().get(id) {
            return Some(*p);
        }
        let (_, made) = tokio::time::timeout(ONE_WAIT, self.look(id))
            .await
            .ok()?
            .ok()?;
        let p = made.published?;
        let mut known = known();
        // shortcut: those that are gone stay in it until there are a thousand, some hundred bytes each
        if known.len() > 1_000 {
            known.clear();
        }
        known.insert(id.clone(), p);
        Some(p)
    }

    async fn remove(&self, id: &str) -> Result<(), HostError> {
        let opts = RemoveContainerOptionsBuilder::new().force(true).build();
        match self.docker.remove_container(id, Some(opts)).await {
            Err(e) if !is_404(&e) => Err(host_err(e)),
            _ => Ok(()),
        }
    }
}

/// The container a node runs in, as Docker has it.
#[derive(Debug, Clone)]
pub struct OwnContainer {
    pub id: String,
    pub name: String,
    /// The image as the container was made with it.
    pub image: String,
    /// Docker restarts it when it ends (any policy but `no`).
    pub restarts: bool,
    /// A compose project owns it: compose, not the node, replaces it.
    pub compose: bool,
}

/// How a container stands, for whoever watches one it made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alive {
    pub running: bool,
    pub exit_code: i64,
    /// How often Docker has restarted it: more than once seen means it keeps ending.
    pub restarts: i64,
    pub error: String,
}

/// The id of the container this process runs in: Docker's own path of it in the mounts, else the hostname, which is its id unless
/// somebody set it.
fn own_id() -> Option<String> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let in_path = |line: &str| {
        let rest = line.split("/containers/").nth(1)?;
        let id = rest.split('/').next()?;
        (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_string())
    };
    mounts.lines().find_map(in_path).or_else(|| {
        let host = std::fs::read_to_string("/etc/hostname").ok()?;
        Some(host.trim().to_string()).filter(|h| !h.is_empty())
    })
}

impl DockerRuntime {
    /// The container this process runs in; an error when it runs outside Docker.
    pub async fn own_container(&self) -> Result<OwnContainer, HostError> {
        let id = own_id()
            .ok_or_else(|| HostError::Other("this process is not in a container".into()))?;
        let r = self
            .docker
            .inspect_container(&id, None)
            .await
            .map_err(host_err)?;
        let host = r.host_config.unwrap_or_default();
        let policy = host.restart_policy.and_then(|p| p.name);
        let restarts = !matches!(
            policy,
            None | Some(RestartPolicyNameEnum::NO | RestartPolicyNameEnum::EMPTY)
        );
        let config = r.config.unwrap_or_default();
        let labels = config.labels.unwrap_or_default();
        Ok(OwnContainer {
            id: r.id.unwrap_or(id),
            name: r
                .name
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_string(),
            image: config.image.unwrap_or_default(),
            restarts: restarts && host.auto_remove != Some(true),
            compose: labels.contains_key("com.docker.compose.project"),
        })
    }

    /// Makes and starts a container beside `of`, with its settings: only the image, the name, `env` and `labels` added differ, and Docker
    /// restarts it unless somebody stops it. The image's own entrypoint is used. It is removed again when it cannot start. The error says whether the container was made (and so the image is to blame).
    pub async fn start_beside(
        &self,
        of: &str,
        image: &str,
        name: &str,
        env: &[(String, String)],
        labels: &[(String, String)],
        forget: &[&str],
    ) -> Result<String, (HostError, bool)> {
        let r = self
            .docker
            .inspect_container(of, None)
            .await
            .map_err(|e| (host_err(e), false))?;
        let c = r.config.unwrap_or_default();
        let mut host = r.host_config.unwrap_or_default();
        host.auto_remove = Some(false);
        host.restart_policy = Some(RestartPolicy {
            name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
            maximum_retry_count: None,
        });
        let mut vars = c.env.unwrap_or_default();
        // what the one before it was told is no word to this one
        vars.retain(|v| !forget.iter().any(|k| v.split('=').next() == Some(*k)));
        vars.retain(|v| {
            !env.iter()
                .any(|(k, _)| v.split('=').next() == Some(k.as_str()))
        });
        vars.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
        let mut all = c.labels.unwrap_or_default();
        all.extend(labels.iter().cloned());
        let body = ContainerCreateBody {
            // the hostname of a container is its id unless set; the new one has its own
            hostname: None,
            user: c.user,
            exposed_ports: c.exposed_ports,
            tty: c.tty,
            open_stdin: c.open_stdin,
            env: Some(vars),
            cmd: c.cmd,
            image: Some(image.to_string()),
            working_dir: c.working_dir.filter(|w| !w.is_empty()),
            labels: Some(all),
            stop_signal: c.stop_signal,
            stop_timeout: c.stop_timeout,
            host_config: Some(host),
            ..Default::default()
        };
        let opts = CreateContainerOptionsBuilder::new().name(name).build();
        let made = self
            .docker
            .create_container(Some(opts), body)
            .await
            .map_err(|e| (host_err(e), false))?;
        if let Err(e) = self.docker.start_container(&made.id, None).await {
            let _ = self.remove(&made.id).await;
            return Err((host_err(e), true));
        }
        Ok(made.id)
    }

    /// How `id` stands; `None` when there is no such container.
    pub async fn alive(&self, id: &str) -> Result<Option<Alive>, HostError> {
        let r = match self.docker.inspect_container(id, None).await {
            Err(e) if is_404(&e) => return Ok(None),
            r => r.map_err(host_err)?,
        };
        let s = r.state.unwrap_or_default();
        Ok(Some(Alive {
            running: s.running.unwrap_or(false) && !s.restarting.unwrap_or(false),
            exit_code: s.exit_code.unwrap_or(0),
            restarts: r.restart_count.unwrap_or(0),
            error: s.error.unwrap_or_default(),
        }))
    }

    /// Docker no longer restarts `id`; with `stop` it is also stopped, and it stays, not removed.
    pub async fn leave(&self, id: &str, stop: bool) -> Result<(), HostError> {
        let policy = RestartPolicy {
            name: Some(RestartPolicyNameEnum::NO),
            maximum_retry_count: None,
        };
        let body = ContainerUpdateBody {
            restart_policy: Some(policy),
            ..Default::default()
        };
        self.docker
            .update_container(id, body)
            .await
            .map_err(host_err)?;
        if stop {
            let opts = StopContainerOptionsBuilder::new().t(30).build();
            match self.docker.stop_container(id, Some(opts)).await {
                Err(e) if !is_404(&e) && !is_not_modified(&e) => return Err(host_err(e)),
                _ => {}
            }
        }
        Ok(())
    }

    /// Docker restarts `id` again when it ends: what `leave` took away.
    pub async fn keep_restarting(&self, id: &str) -> Result<(), HostError> {
        let policy = RestartPolicy {
            name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
            maximum_retry_count: None,
        };
        let body = ContainerUpdateBody {
            restart_policy: Some(policy),
            ..Default::default()
        };
        self.docker
            .update_container(id, body)
            .await
            .map_err(host_err)
    }

    /// The ids of the containers (of any state) that carry `label` with `value`.
    pub async fn with_label(&self, label: &str, value: &str) -> Result<Vec<String>, HostError> {
        let filter = HashMap::from([("label".to_string(), vec![format!("{label}={value}")])]);
        let opts = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filter)
            .build();
        let all = self
            .docker
            .list_containers(Some(opts))
            .await
            .map_err(host_err)?;
        Ok(all.into_iter().filter_map(|c| c.id).collect())
    }

    /// The labels of a pulled image.
    pub async fn image_labels(&self, image: &str) -> Result<HashMap<String, String>, HostError> {
        let r = self.docker.inspect_image(image).await.map_err(host_err)?;
        Ok(r.config.and_then(|c| c.labels).unwrap_or_default())
    }

    /// Removes `id` whatever its state; no error when it is not there.
    pub async fn remove_container(&self, id: &str) -> Result<(), HostError> {
        self.remove(id).await
    }
}

impl DockerRuntime {
    async fn reading(
        &self,
        c: bollard::models::ContainerSummary,
        pids: bool,
    ) -> Option<ContainerReading> {
        let id = c.id?;
        let mut figures = ContainerFigures {
            name: c
                .names
                .iter()
                .flatten()
                .next()
                .map(|n| n.trim_start_matches('/').to_string())
                .unwrap_or_default(),
            deployment: c.labels.and_then(|mut l| l.remove(LABEL_DEPLOYMENT)),
            ports: c.ports.iter().flatten().filter_map(published).collect(),
            ..Default::default()
        };
        figures.ports.sort_unstable();
        figures.ports.dedup();
        let once = StatsOptionsBuilder::new()
            .stream(false)
            .one_shot(true)
            .build();
        let stats = async {
            let mut s = std::pin::pin!(self.docker.stats(&id, Some(once)));
            s.next().await?.ok()
        };
        let top = async {
            if !pids {
                return None;
            }
            let t = self.docker.top_processes(&id, None).await.ok()?;
            let col = t.titles?.iter().position(|t| t == "PID")?;
            let of = |row: &Vec<String>| row.get(col)?.parse().ok();
            Some(t.processes?.iter().filter_map(of).collect())
        };
        let started = async {
            let c = self.docker.inspect_container(&id, None).await.ok()?;
            unix(&c.state?.started_at?)
        };
        let parts = async { tokio::join!(stats, top, started) };
        let Ok((stats, pids, started_at)) = tokio::time::timeout(ONE_WAIT, parts).await else {
            return Some(ContainerReading {
                id,
                figures,
                ..Default::default()
            });
        };
        figures.started_at = started_at;
        let mut cpu = None;
        if let Some(s) = stats {
            figures.ram_mib = s.memory_stats.and_then(|m| {
                // files the kernel keeps and can drop are not the program's; as `docker stats` counts
                let kept = m.stats.as_ref().and_then(|s| {
                    // cgroup v1 has both, and the first then leaves out the containers inside
                    s.get("total_inactive_file")
                        .or_else(|| s.get("inactive_file"))
                });
                Some(m.usage?.saturating_sub(kept.copied().unwrap_or(0)) / (1024 * 1024))
            });
            cpu = s
                .cpu_stats
                .and_then(|c| Some((c.cpu_usage?.total_usage?, c.system_cpu_usage?)));
        }
        Some(ContainerReading {
            id,
            figures,
            cpu,
            pids,
        })
    }
}

#[async_trait]
impl ReadContainers for DockerRuntime {
    async fn readings(
        &self,
        fleet: Option<&str>,
        pids: bool,
    ) -> Result<Vec<ContainerReading>, HostError> {
        // running ones only
        let mut opts = ListContainersOptionsBuilder::new();
        if let Some(f) = fleet {
            let label = vec![format!("{LABEL_FLEET}={f}")];
            opts = opts.filters(&HashMap::from([("label".to_string(), label)]));
        }
        let listed = self.docker.list_containers(Some(opts.build()));
        let listed = tokio::time::timeout(ONE_WAIT, listed)
            .await
            .map_err(|_| HostError::Unreachable("docker did not list in time".into()))?
            .map_err(host_err)?;
        let all = listed.into_iter().map(|c| self.reading(c, pids));
        let read = futures_util::stream::iter(all).buffered(AT_ONCE);
        Ok(read.filter_map(std::future::ready).collect().await)
    }
}

#[async_trait]
impl ContainerRuntime for DockerRuntime {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        let walls = spec.closed.map(|c| c.walls());
        let internal = walls.is_some_and(|w| !w.way_out);
        let network = match &self.network {
            Some(n) if internal => Some(closed_network(n)),
            n => n.clone(),
        };
        if spec.closed.is_some() && (network.is_none() || spec.user().is_none()) {
            return Err(HostError::Refused(format!(
                "{} is closed, and this host has no network or port for it",
                spec.name
            )));
        }
        if let Some(n) = &network {
            self.ensure_network(n, internal).await?;
        }
        match self.docker.inspect_container(&spec.name, None).await {
            Err(e) if is_404(&e) => {}
            Err(e) => return Err(host_err(e)),
            Ok(r) => {
                // Ours: managed; on a node (the only runtime with a network) also of the
                // spec's fleet. Agent and local hosts replace any managed container, as in 0.1.0.
                let ours = r.config.and_then(|c| c.labels).is_some_and(|l| {
                    l.contains_key(LABEL_DEPLOYMENT)
                        && (self.network.is_none()
                            || l.get(LABEL_FLEET) == spec.labels.get(LABEL_FLEET))
                });
                if !ours {
                    return Err(HostError::Refused(format!(
                        "container {} exists and is not managed by archaic-deploy for this fleet",
                        spec.name
                    )));
                }
                self.remove(&spec.name).await?;
            }
        }
        let port_bindings = spec.publish.map(|(bind, host, container)| {
            HashMap::from([(
                format!("{container}/tcp"),
                Some(vec![PortBinding {
                    host_ip: Some(bind.to_string()),
                    host_port: Some(host.to_string()),
                }]),
            )])
        });
        let binds = spec
            .mounts
            .iter()
            .map(|m| {
                let mode = if m.read_only { "ro" } else { "rw" };
                format!("{}:{}:{mode}", m.host_path, m.container_path)
            })
            .collect();
        let user = spec.user();
        let mib = |n: u32| i64::from(n) << 20;
        let body = ContainerCreateBody {
            user: user.map(|u| format!("{u}:{u}")),
            image: Some(spec.image.clone()),
            exposed_ports: spec.publish.map(|(_, _, c)| vec![format!("{c}/tcp")]),
            cmd: Some(spec.args.clone()),
            env: Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            labels: Some(spec.labels.clone().into_iter().collect()),
            host_config: Some(HostConfig {
                binds: Some(binds),
                port_bindings,
                device_requests: (!spec.cpu_only && spec.closed.is_none()).then(|| {
                    vec![DeviceRequest {
                        device_ids: Some(vec![spec.gpu.to_string()]),
                        capabilities: Some(vec![vec!["gpu".to_string()]]),
                        ..Default::default()
                    }]
                }),
                // archaic-deploy restarts containers, not Docker.
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::NO),
                    maximum_retry_count: None,
                }),
                network_mode: network,
                readonly_rootfs: walls.map(|_| true),
                cap_drop: walls.map(|_| vec!["ALL".into()]),
                security_opt: walls.map(|_| vec!["no-new-privileges".into()]),
                memory: walls.map(|w| mib(w.memory_mib)),
                memory_swap: walls.map(|w| mib(w.memory_mib)),
                pids_limit: walls.map(|w| w.pids.into()),
                nano_cpus: walls.map(|w| i64::from(w.cpus) * 1_000_000_000),
                // a compiler runs programs it has made there
                tmpfs: walls.and_then(|w| w.work_mib).zip(user).map(|(size, u)| {
                    let how =
                        format!("rw,exec,nosuid,nodev,size={size}m,mode=0700,uid={u},gid={u}");
                    HashMap::from([("/work".to_string(), how)])
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let opts = CreateContainerOptionsBuilder::new()
            .name(&spec.name)
            .build();
        let made = self
            .docker
            .create_container(Some(opts), body)
            .await
            .map_err(host_err)?;
        self.docker
            .start_container(&made.id, None)
            .await
            .map_err(host_err)?;
        Ok(ContainerId(made.id))
    }

    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        let opts = StopContainerOptionsBuilder::new().t(30).build();
        match self.docker.stop_container(&id.0, Some(opts)).await {
            Err(e) if !is_404(&e) && !is_not_modified(&e) => return Err(host_err(e)),
            _ => {}
        }
        self.remove(&id.0).await
    }

    async fn state(&self, id: &ContainerId) -> Result<ContainerState, HostError> {
        Ok(self.look(id).await?.0)
    }
    async fn logs(&self, id: &ContainerId, tail: usize) -> Result<Vec<String>, HostError> {
        let opts = LogsOptionsBuilder::new()
            .stdout(true)
            .stderr(true)
            .tail(&tail.to_string())
            .build();
        let mut stream = self.docker.logs(&id.0, Some(opts));
        let mut text = String::new();
        while let Some(chunk) = stream.next().await {
            text.push_str(&String::from_utf8_lossy(
                &chunk.map_err(host_err)?.into_bytes(),
            ));
        }
        Ok(text.lines().map(String::from).collect())
    }

    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        let listed = self.listed(None).await?;
        let all = futures_util::stream::iter(listed)
            .map(|c| self.managed(c))
            .buffered(AT_ONCE);
        let all: Vec<Result<_, HostError>> = all.collect().await;
        all.into_iter().filter_map(Result::transpose).collect()
    }

    async fn running(&self, fleet: &str) -> Result<Vec<ManagedContainer>, HostError> {
        let mut out = vec![];
        let runs = |c: &ContainerSummary| {
            c.state
                .is_none_or(|s| s == ContainerSummaryStateEnum::RUNNING)
        };
        for c in self.listed(Some(fleet)).await?.into_iter().filter(runs) {
            out.extend(self.managed(c).await?);
        }
        out.retain(|c| c.state == ContainerState::Running);
        Ok(out)
    }

    async fn pull(&self, image: &str) -> Result<(), HostError> {
        let opts = CreateImageOptionsBuilder::new().from_image(image).build();
        let mut progress = self
            .docker
            .create_image(Some(opts), None, self.auth.clone());
        while let Some(step) = progress.next().await {
            step.map_err(host_err)?;
        }
        Ok(())
    }

    async fn takes(&self, spec: &ContainerSpec) -> Result<(), HostError> {
        match self.docker.inspect_image(&spec.image).await {
            Ok(_) => Ok(()),
            Err(e) if is_404(&e) => Err(HostError::Refused(format!(
                "its image is not on the machine; there: docker pull {}",
                spec.image
            ))),
            Err(e) => Err(host_err(e)),
        }
    }
}

/// 304: already stopped.
fn is_not_modified(e: &Error) -> bool {
    matches!(
        e,
        Error::DockerResponseServerError {
            status_code: 304,
            ..
        }
    )
}

#[cfg(test)]
mod tests {
    use super::unix;

    #[test]
    fn dockers_time_is_read_as_unix_seconds() {
        for (at, want) in [
            ("1970-01-01T00:00:00Z", Some(0)),
            ("2024-02-29T12:30:01.5Z", Some(1_709_209_801)),
            ("2026-12-31T23:59:59.999999999Z", Some(1_798_761_599)),
            // never started
            ("0001-01-01T00:00:00Z", None),
            ("soon", None),
        ] {
            assert_eq!(unix(at), want, "{at}");
        }
    }
}
