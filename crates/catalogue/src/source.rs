//! The one interface behind which every source of models stands.

use std::pin::Pin;

use archaic_deploy_core::{ModelError, ModelFile, ModelVersion, VersionAsk};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::Stream;
use serde::{Deserialize, Serialize};

use crate::Problem;

/// No text of it holds an account.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    #[error("the source's settings: {0}")]
    Settings(String),
    #[error("the source refuses the account")]
    Refused,
    #[error("the source did not answer in time")]
    Silent,
    /// No such model, version or alias.
    #[error("{0}: not there")]
    NotThere(String),
    /// It is there and can't be deployed as it is.
    #[error("{0}")]
    Unusable(String),
    #[error("the source cannot be read: {0}")]
    Other(String),
}

impl From<ModelError> for SourceError {
    fn from(e: ModelError) -> Self {
        Self::Unusable(e.0)
    }
}

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, SourceError>> + Send>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelListing {
    /// By name, then newest first.
    pub models: Vec<ModelVersion>,
    pub problems: Vec<Problem>,
}

#[async_trait]
pub trait ModelSource: Send + Sync {
    /// `mlflow`, `huggingface`, `folder`: the first part of a model's address.
    fn id(&self) -> &str;
    /// Every version there is. What fails for one model stands in `problems`; an error is of the whole source.
    async fn list(&self) -> Result<ModelListing, SourceError>;
    /// The exact version that is asked for, or that the alias means now. Never from memory.
    async fn resolve(&self, name: &str, ask: &VersionAsk) -> Result<ModelVersion, SourceError>;
    /// Its files, each with its sum where the source knows it.
    async fn files(&self, m: &ModelVersion) -> Result<Vec<ModelFile>, SourceError>;
    /// One file, from this byte on.
    async fn read(
        &self,
        m: &ModelVersion,
        path: &str,
        from: u64,
    ) -> Result<ByteStream, SourceError>;
}
