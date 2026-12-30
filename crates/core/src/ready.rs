//! Readiness: what a health probe and a model listing say about a deployment.

use crate::{Deployment, MaxModelLen, ModelId, ServiceKind, Settings};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    pub ok: bool,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    pub id: String,
    pub max_model_len: Option<u32>,
}

/// `None` means no answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Observed {
    pub health: Option<HealthReport>,
    pub models: Option<Vec<ModelEntry>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Expect {
    pub kind: ServiceKind,
    pub model: Option<ModelId>,
    pub min_context: Option<MaxModelLen>,
}

/// Whether the id is one of a catalogue's models, `<source>:<name>@<version>`, which a service cannot say of itself.
fn from_a_source(id: &ModelId) -> bool {
    let id: &str = id.as_ref();
    ["mlflow:", "huggingface:", "folder:"]
        .iter()
        .any(|s| id.strip_prefix(s).is_some_and(|r| r.contains('@')))
}

impl Expect {
    pub fn of(d: &Deployment) -> Self {
        let (model, min_context) = match &d.settings {
            Settings::Vllm(v) => (Some(v.model.clone()), Some(v.max_model_len)),
            // a model of a source of ours (`mlflow:name@3`) has an id that no service knows: it reports the name of its files, and is not asked to say that id
            Settings::Service(s) => (s.model.clone().filter(|m| !from_a_source(m)), None),
        };
        Self {
            kind: d.service.clone(),
            model,
            min_context,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Down,
    Loading,
    Ready,
    Mismatch(String),
}

pub fn evaluate(expect: &Expect, seen: &Observed) -> Readiness {
    let Some(health) = seen.health.as_ref().filter(|h| h.ok) else {
        return Readiness::Down;
    };
    if expect.kind != ServiceKind::Vllm {
        return match (&health.model, &expect.model) {
            (Some(got), Some(want)) if got != want.as_ref() as &str => {
                Readiness::Mismatch(format!("expected {want}, service reports {got}"))
            }
            _ => Readiness::Ready,
        };
    }
    let models = match seen.models.as_deref() {
        None | Some([]) => return Readiness::Loading,
        Some(m) => m,
    };
    let Some(want) = &expect.model else {
        return Readiness::Ready;
    };
    let Some(entry) = models.iter().find(|m| m.id == want.as_ref() as &str) else {
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        return Readiness::Mismatch(format!("expected {want}, server lists {}", ids.join(", ")));
    };
    match (entry.max_model_len, expect.min_context) {
        (Some(got), Some(need)) if got < need.into_inner() => Readiness::Mismatch(format!(
            "{want} serves max_model_len {got}, {} requested",
            need.into_inner()
        )),
        _ => Readiness::Ready,
    }
}
