//! Client for the per-host agent, and the HTTP readiness probe.

use std::time::Duration;

use archaic_deploy_core::{
    ContainerId, ContainerRuntime, ContainerSpec, ContainerState, GpuInfo, GpuSource, HealthReport,
    HostError, ManagedContainer, ModelEntry, Observed, Probe, ServiceKind,
};
use async_trait::async_trait;
use reqwest::{Client, Method, StatusCode};
use serde::{Serialize, de::DeserializeOwned};
use url::Url;

use crate::wire::{ErrorBody, LogsResponse, StartResponse, StateResponse};

/// A host reached through its agent. The key is sent as a bearer token and never printed.
pub struct AgentClient {
    base: Url,
    key: String,
    http: Client,
}

impl AgentClient {
    pub fn new(base: Url, key: String) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("static client config");
        Self { base, key, http }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<reqwest::Response, HostError> {
        let url = self
            .base
            .join(path)
            .map_err(|e| HostError::Other(format!("bad agent url: {e}")))?;
        let mut req = self.http.request(method, url).bearer_auth(&self.key);
        if let Some(b) = body {
            req = req.json(b);
        }
        // `without_url`: the error text must not carry anything but the cause.
        let resp = req
            .send()
            .await
            .map_err(|e| HostError::Unreachable(e.without_url().to_string()))?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<ErrorBody>(&text).map_or(text, |b| b.error);
        Err(HostError::Refused(match status {
            StatusCode::FORBIDDEN => format!("refused by the agent policy: {msg}"),
            StatusCode::NOT_FOUND => format!("not found: {msg}"),
            _ => msg,
        }))
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T, HostError> {
        self.send(method, path, body)
            .await?
            .json()
            .await
            .map_err(|e| HostError::Other(format!("bad agent reply: {}", e.without_url())))
    }
}

#[async_trait]
impl ContainerRuntime for AgentClient {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        let r: StartResponse = self.json(Method::POST, "v1/containers", Some(spec)).await?;
        Ok(r.id)
    }
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        let path = format!("v1/containers/{}/stop", id.0);
        self.send(Method::POST, &path, None::<&()>).await.map(drop)
    }
    async fn state(&self, id: &ContainerId) -> Result<ContainerState, HostError> {
        let path = format!("v1/containers/{}", id.0);
        match self
            .json::<StateResponse>(Method::GET, &path, None::<&()>)
            .await
        {
            Ok(r) => Ok(r.state),
            // The agent answers 404 for a removed or foreign container.
            Err(HostError::Refused(m)) if m.starts_with("not found") => Ok(ContainerState::Missing),
            Err(e) => Err(e),
        }
    }
    async fn logs(&self, id: &ContainerId, tail: usize) -> Result<Vec<String>, HostError> {
        let path = format!("v1/containers/{}/logs?tail={tail}", id.0);
        let r: LogsResponse = self.json(Method::GET, &path, None::<&()>).await?;
        Ok(r.lines)
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        self.json(Method::GET, "v1/containers", None::<&()>).await
    }
}

#[async_trait]
impl GpuSource for AgentClient {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        self.json(Method::GET, "v1/gpus", None::<&()>).await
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
