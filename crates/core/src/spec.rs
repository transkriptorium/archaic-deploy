use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::{Closed, Deployment, Mount, ServiceKind, Settings};

pub const LABEL_DEPLOYMENT: &str = "archaic-deploy.deployment";
pub const LABEL_FLEET: &str = "archaic-deploy.fleet";
pub const LABEL_SPEC_HASH: &str = "archaic-deploy.spec-hash";
/// See `Manager::set_owner`.
pub const LABEL_STARTED_BY: &str = "archaic-deploy.started-by";
/// On an image, not on a container we make: what the service says about itself (see `describe`).
pub const LABEL_SERVICE: &str = "archaic-deploy.service";
pub const CONTAINER_PORT: u16 = 8000;

/// The agent's wire body. `publish` is (bind, host port, container port).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    pub publish: Option<(IpAddr, u16, u16)>,
    pub gpu: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cpu_only: bool,
    pub mounts: Vec<Mount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<Closed>,
}

impl ContainerSpec {
    /// The user a closed container runs as.
    pub fn user(&self) -> Option<u32> {
        let (_, port, _) = self.publish?;
        self.closed.map(|_| Closed::user(port))
    }
}

/// sha256 hex of the spec without its labels: what decides whether a container must be replaced.
pub fn spec_hash(spec: &ContainerSpec) -> Result<String, serde_json::Error> {
    use sha2::{Digest, Sha256};
    let bare = ContainerSpec {
        labels: BTreeMap::new(),
        ..spec.clone()
    };
    let json = serde_json::to_vec(&bare)?;
    Ok(Sha256::digest(json)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

pub fn container_spec(
    d: &Deployment,
    fleet: Option<&str>,
) -> Result<ContainerSpec, serde_json::Error> {
    debug_assert_eq!(
        d.service == ServiceKind::Vllm,
        matches!(d.settings, Settings::Vllm(_)),
        "service and settings disagree"
    );
    let port = CONTAINER_PORT.to_string();
    let (args, env, mounts) = match &d.settings {
        Settings::Vllm(v) => {
            let mut a: Vec<String> = [
                "--model",
                v.model_path.as_deref().unwrap_or(v.model.as_ref()),
                "--host",
                "0.0.0.0",
                "--port",
                &port,
                "--max-model-len",
                &v.max_model_len.to_string(),
                "--gpu-memory-utilization",
                &v.gpu_memory_utilization.to_string(),
                "--max-num-seqs",
                &v.max_num_seqs.to_string(),
            ]
            .map(String::from)
            .into();
            if let Some(n) = v.max_num_batched_tokens {
                a.extend(["--max-num-batched-tokens".into(), n.to_string()]);
            }
            if !v.limit_mm_per_prompt.is_empty() {
                let json = serde_json::to_string(&v.limit_mm_per_prompt)?;
                a.extend(["--limit-mm-per-prompt".into(), json]);
            }
            if v.model_path.is_some() {
                a.extend(["--served-model-name".into(), v.model.to_string()]);
            }
            a.extend(["--generation-config".into(), "vllm".into()]);
            a.extend(v.extra_args.iter().cloned());
            (a, v.env.clone(), v.mounts.clone())
        }
        Settings::Service(s) => {
            let mut a = vec![port];
            a.extend(s.args.iter().cloned());
            (a, s.env.clone(), s.mounts.clone())
        }
    };
    let closed = match &d.settings {
        Settings::Service(s) => s.closed,
        Settings::Vllm(_) => None,
    };
    let mut spec = ContainerSpec {
        name: format!("archaic-deploy-{}", d.name),
        image: d.image.to_string(),
        args,
        env,
        labels: BTreeMap::from([(LABEL_DEPLOYMENT.to_string(), d.name.to_string())]),
        publish: Some((
            d.placement.bind.ip(),
            d.placement.port.into_inner(),
            CONTAINER_PORT,
        )),
        gpu: d.placement.gpu,
        cpu_only: d.placement.cpu_only || closed.is_some(),
        mounts,
        closed,
    };
    let hash = spec_hash(&spec)?;
    spec.labels.insert(LABEL_SPEC_HASH.to_string(), hash);
    if let Some(f) = fleet {
        spec.labels.insert(LABEL_FLEET.to_string(), f.to_string());
    }
    Ok(spec)
}
