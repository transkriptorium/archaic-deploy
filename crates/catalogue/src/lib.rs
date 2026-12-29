//! Reads what can be deployed: services from an image registry, models from MLflow, Hugging Face or a folder. Reading only, and only
//! the hosts its settings name.

pub mod folder;
mod http;
pub mod huggingface;
pub mod mlflow;
pub mod registry;
pub mod send;
pub mod source;
pub mod store;

pub use folder::Folder;
pub use http::{Account, Token};
pub use huggingface::{FORMATS, HfCfg, HfModel, HuggingFace};
pub use mlflow::{Mlflow, MlflowCfg};
pub use registry::*;
pub use send::*;
pub use source::*;
pub use store::*;

/// Something of a source that could not be read; the rest of the reading stands.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Problem {
    /// A repository, `repository:tag`, a model and its version, or the source's host.
    pub what: String,
    pub why: String,
    pub kind: Kind,
}

/// What a problem means for who keeps an earlier reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The source said clearly that it is not there, or it was read whole and can't be used as it is. What was read of it before
    /// is over.
    Gone,
    /// Everything else: not asked, no answer, or none that is clear. What was read of it before is the best there is.
    Unread,
    /// A remark. What it speaks of is listed.
    Note,
}
