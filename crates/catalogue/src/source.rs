//! The one interface behind which every source of models stands.

use std::pin::Pin;

use archaic_deploy_core::{ModelError, ModelFile, ModelVersion, VersionAsk};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use reqwest::header::CONTENT_RANGE;
use serde::{Deserialize, Serialize};

use crate::{Kind, Problem, http};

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
    /// About this one model, no answer that is clear.
    #[error("{0}")]
    Unsure(String),
    #[error("the source cannot be read: {0}")]
    Other(String),
}

impl SourceError {
    /// What it means for the one model that it is about.
    pub(crate) fn kind(&self) -> Kind {
        match self {
            Self::NotThere(_) | Self::Unusable(_) => Kind::Gone,
            Self::Settings(_) | Self::Refused | Self::Silent | Self::Unsure(_) | Self::Other(_) => {
                Kind::Unread
            }
        }
    }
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
    /// One of its files, as `files` listed it, from this byte on: exactly the rest of it, or an error.
    async fn read(
        &self,
        m: &ModelVersion,
        f: &ModelFile,
        from: u64,
    ) -> Result<ByteStream, SourceError>;
}

/// `from` without its first `skip` bytes, and with exactly `want` after them. A file that changed since it was listed ends in
/// an error, never in fewer or more bytes that pass for it.
pub(crate) fn exactly(from: ByteStream, skip: u64, want: u64) -> ByteStream {
    let changed =
        || SourceError::Other("the file is not as long as it was listed: it changed".into());
    Box::pin(stream::try_unfold(
        (from, skip, want),
        move |(mut s, mut skip, mut want)| async move {
            while let Some(c) = s.next().await {
                let mut c = c?;
                let cut = skip.min(c.len() as u64);
                skip -= cut;
                let rest = c.split_off(cut as usize);
                want = want.checked_sub(rest.len() as u64).ok_or_else(changed)?;
                if !rest.is_empty() {
                    return Ok(Some((rest, (s, skip, want))));
                }
            }
            match (skip, want) {
                (0, 0) => Ok(None),
                _ => Err(changed()),
            }
        },
    ))
}

/// The rest of `f` from this byte on, out of the answer to a question for just that, checked against how long it was listed.
pub(crate) fn rest_of(
    r: reqwest::Response,
    f: &ModelFile,
    from: u64,
) -> Result<ByteStream, SourceError> {
    let changed = || SourceError::Other(format!("{} is not as it was listed: it changed", f.path));
    let want = f.size.checked_sub(from).ok_or_else(changed)?;
    // a server may send the whole file all the same
    let part = r.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let says = match part {
        true => {
            let range = r.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok());
            let all = format!("bytes {from}-{}/", f.size.saturating_sub(1));
            let of = range.and_then(|r| r.strip_prefix(&all));
            of.is_some_and(|total| total == "*" || total == f.size.to_string())
        }
        false => r.content_length().is_none_or(|n| n == f.size),
    };
    if !says {
        return Err(changed());
    }
    let body = stream::try_unfold(r, |mut r| async move {
        let c = r.chunk().await;
        let c = c.map_err(|e| SourceError::Other(http::text(e)))?;
        Ok(c.map(|c| (c, r)))
    });
    Ok(exactly(Box::pin(body), if part { 0 } else { from }, want))
}
