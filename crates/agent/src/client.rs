//! Client for the per-host agent, and the HTTP readiness probe.

use std::time::Duration;

use archaic_deploy_core::{
    ContainerId, ContainerRuntime, ContainerSpec, ContainerState, DeploymentName, GpuInfo,
    GpuSource, HealthReport, HostError, ManagedContainer, ModelEntry, Observed, Probe, ServiceKind,
    VERSION_HEADER,
};
use async_trait::async_trait;
use reqwest::{Client, Method, StatusCode};
use serde::{Serialize, de::DeserializeOwned};
use url::Url;

use crate::wire::{ErrorBody, ErrorCode, LogsResponse, StartResponse, StateResponse};

/// The bearer key; Debug never shows it.
struct Key(String);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

const SHORT: Duration = Duration::from_secs(10);
/// Docker's stop waits up to 30 s before it kills.
const LONG: Duration = Duration::from_secs(60);

/// What `send` can fail with; a 404 the agent itself sent is kept apart.
enum Fail {
    NotFound(String),
    Host(HostError),
}

impl From<Fail> for HostError {
    fn from(f: Fail) -> Self {
        match f {
            Fail::NotFound(m) => HostError::Refused(format!("not found: {m}")),
            Fail::Host(e) => e,
        }
    }
}

/// A host reached through its agent. The key is sent as a bearer token and never printed.
#[derive(Debug)]
pub struct AgentClient {
    base: Url,
    key: Key,
    http: Client,
}

impl AgentClient {
    pub fn new(base: Url, key: String) -> Self {
        let http = Client::builder().build().expect("static client config");
        Self {
            base,
            key: Key(key),
            http,
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
        timeout: Duration,
    ) -> Result<reqwest::Response, Fail> {
        let url = self
            .base
            .join(path)
            .map_err(|e| Fail::Host(HostError::Other(format!("bad agent url: {e}"))))?;
        let mut req = self
            .http
            .request(method, url)
            .bearer_auth(&self.key.0)
            .timeout(timeout);
        if let Some(b) = body {
            req = req.json(b);
        }
        // `without_url`: the error text must not carry anything but the cause.
        let resp = req
            .send()
            .await
            .map_err(|e| Fail::Host(HostError::Unreachable(e.without_url().to_string())))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let text = resp.text().await.unwrap_or_default();
        let parsed = serde_json::from_str::<ErrorBody>(&text).ok();
        let msg = parsed.as_ref().map_or(text, |b| b.error.clone());
        let code = parsed.map(|b| b.code);
        Err(match status {
            StatusCode::NOT_FOUND if code == Some(ErrorCode::NotFound) => Fail::NotFound(msg),
            // A 404 without the agent's body is a wrong base URL or a proxy.
            StatusCode::NOT_FOUND => {
                Fail::Host(HostError::Other(format!("agent answered 404: {msg}")))
            }
            StatusCode::FORBIDDEN => Fail::Host(HostError::Refused(format!(
                "refused by the agent policy: {msg}"
            ))),
            StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT => Fail::Host(HostError::Unreachable(msg)),
            StatusCode::CONFLICT | StatusCode::UNAUTHORIZED => Fail::Host(HostError::Refused(msg)),
            _ => Fail::Host(HostError::Other(format!("agent answered {status}: {msg}"))),
        })
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
        timeout: Duration,
    ) -> Result<T, Fail> {
        self.send(method, path, body, timeout)
            .await?
            .json()
            .await
            .map_err(|e| {
                Fail::Host(HostError::Other(format!(
                    "bad agent reply: {}",
                    e.without_url()
                )))
            })
    }
}

#[async_trait]
impl ContainerRuntime for AgentClient {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        let r: StartResponse = self
            .json(Method::POST, "v1/containers", Some(spec), LONG)
            .await?;
        Ok(r.id)
    }
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        let path = format!("v1/containers/{}/stop", id.0);
        match self.send(Method::POST, &path, None::<&()>, LONG).await {
            // Already gone is stopped.
            Ok(_) | Err(Fail::NotFound(_)) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
    async fn state(&self, id: &ContainerId) -> Result<ContainerState, HostError> {
        let path = format!("v1/containers/{}", id.0);
        match self
            .json::<StateResponse>(Method::GET, &path, None::<&()>, SHORT)
            .await
        {
            Ok(r) => Ok(r.state),
            // The agent answers 404 for a removed or foreign container.
            Err(Fail::NotFound(_)) => Ok(ContainerState::Missing),
            Err(e) => Err(e.into()),
        }
    }
    async fn logs(&self, id: &ContainerId, tail: usize) -> Result<Vec<String>, HostError> {
        let path = format!("v1/containers/{}/logs?tail={tail}", id.0);
        let r: LogsResponse = self.json(Method::GET, &path, None::<&()>, SHORT).await?;
        Ok(r.lines)
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        Ok(self
            .json(Method::GET, "v1/containers", None::<&()>, SHORT)
            .await?)
    }
    /// One of 0.5.0 cannot be asked, and takes the digits at the end of a container's name for a part of the deployment's name,
    /// which has a limit.
    async fn takes(&self, spec: &ContainerSpec) -> Result<(), HostError> {
        let r = self.send(Method::GET, "v1/containers", None::<&()>, SHORT);
        if r.await?.headers().contains_key(VERSION_HEADER) {
            self.send(Method::POST, "v1/takes", Some(spec), SHORT)
                .await?;
            return Ok(());
        }
        let name = spec.name.strip_prefix("archaic-deploy-");
        if name.is_none_or(|n| DeploymentName::try_new(n).is_ok()) {
            return Ok(());
        }
        Err(HostError::Refused(format!(
            "its agent is of a version that takes no container name as long as {}: update the agent",
            spec.name
        )))
    }
    /// Deliberately nothing: the agent host pulls its own images (`docker run` does), and its API has no pull.
    async fn pull(&self, _image: &str) -> Result<(), HostError> {
        Ok(())
    }
}

#[async_trait]
impl GpuSource for AgentClient {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        Ok(self
            .json(Method::GET, "v1/gpus", None::<&()>, SHORT)
            .await?)
    }
}

/// Probes `/health` and, for vLLM, `/v1/models`.
pub struct HttpProbe {
    http: Client,
}

impl Default for HttpProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpProbe {
    pub fn new() -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .expect("static client config");
        Self { http }
    }

    async fn get(&self, base: &Url, path: &str) -> Option<String> {
        let r = self.http.get(base.join(path).ok()?).send().await.ok()?;
        if !r.status().is_success() {
            return None;
        }
        r.text().await.ok()
    }
}

#[async_trait]
impl Probe for HttpProbe {
    async fn probe(&self, base: &Url, kind: ServiceKind) -> Observed {
        let health = self.get(base, "health").await.map(|body| {
            // vLLM answers an empty 200; services answer JSON that may say otherwise.
            let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            HealthReport {
                ok: v.get("ok").and_then(|o| o.as_bool()).unwrap_or(true),
                model: v.get("model").and_then(|m| m.as_str()).map(String::from),
            }
        });
        let models = if kind == ServiceKind::Vllm {
            self.get(base, "v1/models").await.and_then(|body| {
                let v: serde_json::Value = serde_json::from_str(&body).ok()?;
                let data = v.get("data")?.as_array()?;
                Some(
                    data.iter()
                        .filter_map(|m| {
                            Some(ModelEntry {
                                id: m.get("id")?.as_str()?.to_string(),
                                max_model_len: m
                                    .get("max_model_len")
                                    .and_then(|n| n.as_u64())
                                    .and_then(|n| u32::try_from(n).ok()),
                            })
                        })
                        .collect(),
                )
            })
        } else {
            None
        };
        Observed { health, models }
    }
}
