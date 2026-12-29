//! Needs: what a recipe asks for ("vllm, model X, at least N context"), matched to a deployment.

use serde::{Deserialize, Serialize};
use url::Url;

use crate::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Need {
    pub service: ServiceKind,
    #[serde(default)]
    pub model: Option<ModelId>,
    #[serde(default)]
    pub min_context: Option<MaxModelLen>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Endpoint {
    pub name: DeploymentName,
    pub url: Url,
}

fn describe(n: &Need) -> String {
    let mut s = format!("{:?}", n.service).to_lowercase();
    if let Some(m) = &n.model {
        s += &format!(", model {m}");
    }
    if let Some(c) = &n.min_context {
        s += &format!(", context >= {c}");
    }
    s
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum NeedError {
    #[error("no deployment for: {}", describe(.0))]
    NoDeployment(Need),
    #[error("no deployment matches ({}); deployed: {}", describe(.need), list(.candidates))]
    Mismatch {
        need: Need,
        candidates: Vec<(DeploymentName, String)>,
    },
    #[error("{name} is {state:?}{}", reason_suffix(.reason))]
    NotReady {
        name: DeploymentName,
        state: State,
        reason: Option<String>,
    },
    #[error("{name} did not become ready in time (still {state:?})")]
    Timeout { name: DeploymentName, state: State },
    #[error("{name} failed: {reason}")]
    Failed {
        name: DeploymentName,
        reason: String,
    },
    /// Starting the deployment failed on its host; same kinds as `/start`.
    #[error(transparent)]
    Host(HostError),
    #[error("{0}")]
    Manager(String),
}

fn list(c: &[(DeploymentName, String)]) -> String {
    c.iter()
        .map(|(n, r)| format!("{n} ({r})"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn reason_suffix(r: &Option<String>) -> String {
    r.as_ref().map(|r| format!(": {r}")).unwrap_or_default()
}

pub struct Candidate<'a> {
    pub deployment: &'a Deployment,
    pub status: &'a Status,
    /// Failed because the server did not match the declaration: never restarted.
    pub mismatched: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Resolution {
    Ready(Endpoint),
    Startable(DeploymentName),
    Unavailable(NeedError),
}

/// `Err` says which part of the deployment differs from the need.
pub fn matches(need: &Need, d: &Deployment) -> Result<(), String> {
    if d.service != need.service {
        return Err(format!("service is {:?}", d.service).to_lowercase());
    }
    if let Settings::Vllm(v) = &d.settings {
        if need.model.as_ref().is_some_and(|m| *m != v.model) {
            return Err(format!("model is {}", v.model));
        }
        if let Some(c) = need.min_context.as_ref().filter(|c| v.max_model_len < **c) {
            return Err(format!("context is {}, need {}", v.max_model_len, c));
        }
    } else if let Settings::Service(s) = &d.settings
        && s.model.as_ref() != need.model.as_ref()
    {
        // a need that names a model is met by that one alone, and a need that names none never by one that runs a model: a step that
        // asks for the service as it is must not be sent to the deployment that another step chose a model for
        return Err(match (&s.model, &need.model) {
            (Some(has), Some(_)) => format!("model is {has}"),
            (Some(has), None) => format!("it runs the model {has}, and none is asked for"),
            (None, _) => "serves no model".into(),
        });
    }
    Ok(())
}

pub fn resolve(need: &Need, candidates: &[Candidate]) -> Resolution {
    let hits: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| matches(need, c.deployment).is_ok())
        .collect();
    let endpoint = |c: &Candidate| Endpoint {
        name: c.status.name.clone(),
        url: c
            .status
            .url
            .clone()
            .expect("a managed deployment has a url"),
    };
    if let Some(c) = hits.iter().find(|c| c.status.state == State::Ready) {
        return Resolution::Ready(endpoint(c));
    }
    let not_ready = |c: &Candidate| {
        Resolution::Unavailable(NeedError::NotReady {
            name: c.status.name.clone(),
            state: c.status.state,
            reason: c.status.last_failure.clone(),
        })
    };
    // Deliberate: a model already coming up is waited for, not joined by a second one.
    if let Some(c) = hits
        .iter()
        .find(|c| matches!(c.status.state, State::Starting | State::Loading))
    {
        return not_ready(c);
    }
    let startable = hits.iter().find(|c| {
        c.deployment.policy.kind == PolicyKind::OnDemand
            && match c.status.state {
                State::Pending => true,
                State::Stopped => !c.status.held,
                State::Failed => !c.mismatched,
                _ => false,
            }
    });
    if let Some(c) = startable {
        return Resolution::Startable(c.status.name.clone());
    }
    if let Some(c) = hits.iter().find(|c| c.mismatched) {
        return Resolution::Unavailable(NeedError::Mismatch {
            need: need.clone(),
            candidates: vec![(
                c.status.name.clone(),
                c.status.last_failure.clone().unwrap_or_default(),
            )],
        });
    }
    if let Some(c) = hits.first() {
        return not_ready(c);
    }
    let same_kind: Vec<_> = candidates
        .iter()
        .filter_map(|c| {
            let why = matches(need, c.deployment).unwrap_err();
            (c.deployment.service == need.service).then(|| (c.status.name.clone(), why))
        })
        .collect();
    Resolution::Unavailable(if same_kind.is_empty() {
        NeedError::NoDeployment(need.clone())
    } else {
        NeedError::Mismatch {
            need: need.clone(),
            candidates: same_kind,
        }
    })
}
