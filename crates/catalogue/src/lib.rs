//! Reads what can be deployed: services from an image registry, models from MLflow, Hugging Face or a folder. Reading only, and only
//! the hosts its settings name.

pub mod folder;
mod http;
pub mod huggingface;
pub mod mlflow;
pub mod registry;
pub mod source;
pub mod store;

pub use folder::Folder;
pub use http::{Account, Token};
pub use huggingface::{FORMATS, HfCfg, HfModel, HuggingFace};
pub use mlflow::{Mlflow, MlflowCfg};
pub use registry::*;
pub use source::*;
pub use store::*;

/// Something of a source that could not be read; the rest of the reading stands.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Problem {
    /// A repository, `repository:tag`, a model and its version, or the source's host.
    pub what: String,
    pub why: String,
}
