//! Taking a model from its source to a node. The side that holds the source's account reads the files and sends them in parts;
//! the node and its services never see an account, and a node checks every file against its sum before the model is whole.

use archaic_deploy_core::{ModelFile, ModelVersion, digest_of};
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{MAX_PART, Missing, ModelSource, Put, SourceError};

/// The bytes of one part: well under what a node takes.
const PART: usize = 8 << 20;
/// How often one file is taken up again at the byte the node names.
const TRIES: usize = 3;

/// What a node says to a part or to an announcement; the control's side of the tunnel makes it out of the node's answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NodeError {
    /// 409: the file goes on at this byte.
    #[error("the file goes on at byte {0}")]
    GoOnAt(u64),
    /// 422: what arrived is not what was announced.
    #[error("{0}")]
    Wrong(String),
    /// No room, no answer, a disk: the node's own words.
    #[error("{0}")]
    Other(String),
}

/// A node's store of models, as the tunnel offers it (`PUT weights/<digest>` and `PUT weights/<digest>/part`).
#[async_trait]
pub trait NodeWeights: Send + Sync {
    async fn announce(&self, digest: &str, files: &[ModelFile]) -> Result<Vec<Missing>, NodeError>;
    async fn part(
        &self,
        digest: &str,
        path: &str,
        offset: u64,
        bytes: Bytes,
    ) -> Result<Put, NodeError>;
}

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error(transparent)]
    Source(#[from] SourceError),
    /// The source gives other bytes than those whose sums were kept. Nothing of such a file is sent on.
    #[error(
        "{0}: the source gives other bytes than those of the sums that were kept; this version is not sent"
    )]
    Changed(String),
    #[error("the node: {0}")]
    Node(#[from] NodeError),
    #[error("{0}")]
    Other(String),
}

/// The files of one version that a service takes, each with its sum, and the digest that names them. A version does not change,
/// so whoever holds it keeps it: it can be sent again without the source being read for the sums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pinned {
    pub digest: String,
    pub files: Vec<ModelFile>,
}

impl Pinned {
    /// `files` are those that the service takes (what the source lists, selected), with or without sums.
    pub async fn read(
        source: &dyn ModelSource,
        m: &ModelVersion,
        files: &[ModelFile],
        kept: Option<&Pinned>,
    ) -> Result<Pinned, SendError> {
        if files.is_empty() {
            return Err(SendError::Other("no file of this model is taken".into()));
        }
        let mut done = Vec::with_capacity(files.len());
        for f in files {
            let known = kept.and_then(|k| k.files.iter().find(|k| k.path == f.path));
            if kept.is_some() && known.is_none_or(|k| k.size != f.size) {
                return Err(SendError::Changed(f.path.clone()));
            }
            let sum = match known.and_then(|k| k.sha256.clone()) {
                Some(s) => s,
                None => sum_of(source, m, f).await?,
            };
            if f.sha256.as_ref().is_some_and(|s| *s != sum) {
                return Err(SendError::Changed(f.path.clone()));
            }
            done.push(ModelFile {
                path: f.path.clone(),
                size: f.size,
                sha256: Some(sum),
            });
        }
        if kept.is_some_and(|k| k.files.len() != done.len()) {
            return Err(SendError::Changed("the list of files".into()));
        }
        let digest = digest_of(&done).map_err(|e| SendError::Other(e.0))?;
        Ok(Pinned {
            digest,
            files: done,
        })
    }
}

async fn sum_of(
    source: &dyn ModelSource,
    m: &ModelVersion,
    f: &ModelFile,
) -> Result<String, SendError> {
    let mut h = Sha256::new();
    let mut s = source.read(m, f, 0).await?;
    while let Some(c) = s.next().await {
        h.update(c?);
    }
    Ok(hex(&h.finalize()))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Sends what the node still lacks of the model, from where each file stopped. Done when the node says that all of it is there.
pub async fn send(
    source: &dyn ModelSource,
    m: &ModelVersion,
    pinned: &Pinned,
    node: &dyn NodeWeights,
) -> Result<(), SendError> {
    let missing = node.announce(&pinned.digest, &pinned.files).await?;
    for Missing { path, have } in missing {
        let f = pinned
            .files
            .iter()
            .find(|f| f.path == path)
            .ok_or_else(|| {
                SendError::Other(format!(
                    "{path}: the node asks for a file that was not announced"
                ))
            })?;
        let mut from = have;
        let mut tries = 0;
        loop {
            match send_file(source, m, pinned, f, from, node).await {
                Err(SendError::Node(NodeError::GoOnAt(at))) if tries < TRIES && at <= f.size => {
                    tries += 1;
                    from = at;
                }
                r => {
                    r?;
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn send_file(
    source: &dyn ModelSource,
    m: &ModelVersion,
    pinned: &Pinned,
    f: &ModelFile,
    from: u64,
    node: &dyn NodeWeights,
) -> Result<(), SendError> {
    const _: () = assert!(PART as u64 <= MAX_PART);
    let mut s = source.read(m, f, from).await?;
    let (mut offset, mut buf, mut sum) = (from, BytesMut::new(), Sha256::new());
    let mut ended = false;
    while !ended {
        while buf.len() < PART {
            match s.next().await {
                Some(c) => {
                    let c = c?;
                    sum.update(&c);
                    buf.extend_from_slice(&c);
                }
                None => {
                    ended = true;
                    break;
                }
            }
        }
        // the whole file is known before its last part goes: a file that changed is not sent to its end
        if ended && from == 0 && f.sha256.as_deref() != Some(hex(&sum.clone().finalize()).as_str())
        {
            return Err(SendError::Changed(f.path.clone()));
        }
        let part = buf.split().freeze();
        let n = part.len() as u64;
        let put = node
            .part(&pinned.digest, &f.path, offset, part)
            .await
            .map_err(|e| match e {
                NodeError::Wrong(w) => SendError::Changed(format!("{}: {w}", f.path)),
                e => e.into(),
            })?;
        offset += n;
        if ended && put.have != f.size {
            return Err(SendError::Other(format!(
                "{}: the node has {} of {} bytes",
                f.path, put.have, f.size
            )));
        }
    }
    Ok(())
}
