//! Docker access for archaic-deploy.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use archaic_deploy_core::{
    ContainerId, ContainerRuntime, ContainerSpec, ContainerState, DeploymentName, HostError,
    LABEL_DEPLOYMENT, LABEL_FLEET, ManagedContainer,
};
use async_trait::async_trait;
use bollard::{
    Docker,
    auth::DockerCredentials,
    errors::Error,
    models::{
        ContainerCreateBody, ContainerStateStatusEnum, DeviceRequest, HostConfig,
        NetworkCreateRequest, PortBinding, RestartPolicy, RestartPolicyNameEnum,
    },
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, ListContainersOptionsBuilder,
        LogsOptionsBuilder, RemoveContainerOptionsBuilder, StopContainerOptionsBuilder,
    },
};
use futures_util::StreamExt;

pub struct DockerRuntime {
    docker: Docker,
    /// A bridge network every started container joins, created on first use
    /// with inter-container traffic off.
    network: Option<String>,
    network_ready: AtomicBool,
    auth: Option<DockerCredentials>,
}

const ICC: &str = "com.docker.network.bridge.enable_icc";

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
            docker,
            network: None,
            network_ready: AtomicBool::new(false),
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
    /// inter-container traffic on, since it would not isolate anything.
    async fn ensure_network(&self, name: &str) -> Result<(), HostError> {
        if self.network_ready.load(Ordering::Relaxed) {
            return Ok(());
        }
        let found = match self.docker.inspect_network(name, None).await {
            Err(e) if is_404(&e) => {
                let req = NetworkCreateRequest {
                    name: name.into(),
                    driver: Some("bridge".into()),
                    options: Some(HashMap::from([(ICC.to_string(), "false".to_string())])),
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
            let icc_off = n
                .options
                .is_some_and(|o| o.get(ICC).is_some_and(|v| v == "false"));
            if !icc_off {
                return Err(HostError::Refused(format!(
                    "network {name} exists without {ICC}=false"
                )));
            }
        }
        self.network_ready.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn remove(&self, id: &str) -> Result<(), HostError> {
        let opts = RemoveContainerOptionsBuilder::new().force(true).build();
        match self.docker.remove_container(id, Some(opts)).await {
            Err(e) if !is_404(&e) => Err(host_err(e)),
            _ => Ok(()),
        }
    }
}

#[async_trait]
impl ContainerRuntime for DockerRuntime {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        if let Some(n) = &self.network {
            self.ensure_network(n).await?;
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
        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            exposed_ports: spec.publish.map(|(_, _, c)| vec![format!("{c}/tcp")]),
            cmd: Some(spec.args.clone()),
            env: Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            labels: Some(spec.labels.clone().into_iter().collect()),
            host_config: Some(HostConfig {
                binds: Some(binds),
                port_bindings,
                device_requests: (!spec.cpu_only).then(|| {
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
                network_mode: self.network.clone(),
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
        match self.docker.inspect_container(&id.0, None).await {
            Err(e) if is_404(&e) => Ok(ContainerState::Missing),
            Err(e) => Err(host_err(e)),
            Ok(r) => {
                let s = r.state.unwrap_or_default();
                Ok(if s.running.unwrap_or(false) {
                    ContainerState::Running
                } else if s.status == Some(ContainerStateStatusEnum::CREATED) {
                    // Never ran: not a clean exit. The core enum has no "starting".
                    ContainerState::Exited { code: -1 }
                } else {
                    ContainerState::Exited {
                        code: s.exit_code.unwrap_or(0),
                    }
                })
            }
        }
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
        let filters = HashMap::from([("label".to_string(), vec![LABEL_DEPLOYMENT.to_string()])]);
        let opts = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filters)
            .build();
        let listed = self
            .docker
            .list_containers(Some(opts))
            .await
            .map_err(host_err)?;
        let mut out = Vec::new();
        for c in listed {
            let labels: std::collections::BTreeMap<String, String> =
                c.labels.unwrap_or_default().into_iter().collect();
            let (Some(id), Some(label)) = (c.id, labels.get(LABEL_DEPLOYMENT).cloned()) else {
                continue;
            };
            let Ok(deployment) = DeploymentName::try_new(label) else {
                continue;
            };
            let name = c
                .names
                .as_ref()
                .and_then(|n| n.first())
                .map(|n| n.trim_start_matches('/').to_string())
                .unwrap_or_default();
            let id = ContainerId(id);
            let state = self.state(&id).await?;
            let published = c.ports.as_ref().and_then(|p| {
                p.iter().find_map(|p| {
                    Some((p.public_port?, p.ip.as_deref().and_then(|s| s.parse().ok())))
                })
            });
            out.push(ManagedContainer {
                name,
                id,
                deployment,
                state,
                labels,
                image: c.image.unwrap_or_default(),
                port: published.map(|p| p.0),
                port_ip: published.and_then(|p| p.1),
            });
        }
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
