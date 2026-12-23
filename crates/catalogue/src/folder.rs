//! Models that stand in a folder of this machine: `<root>/<name>/<version>/` with the model's files and `SHA256SUMS`, as
//! `sha256sum` writes it, over all of them. The sums are taken as they stand: whoever fetches the files compares them
//! (`Store` does), and a list of many models would take hours otherwise.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use archaic_deploy_core::{ModelFacts, ModelFile, ModelVersion, VersionAsk, check_model_path};
use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{ByteStream, Kind, ModelListing, ModelSource, Problem, SourceError, source::exactly};

const SUMS: &str = "SHA256SUMS";
const PIECE: usize = 1 << 20;

pub struct Folder {
    root: PathBuf,
}

fn other(e: std::io::Error) -> SourceError {
    SourceError::Other(e.to_string())
}

/// The plain folders in `at`, by name. A link is none, and neither is a name that is no word.
fn folders(at: &Path) -> std::io::Result<Vec<String>> {
    let mut all = Vec::new();
    for e in std::fs::read_dir(at)? {
        let e = e?;
        let name = e.file_name().into_string().ok();
        if let (Some(n), true) = (name.filter(|n| is_name(n)), e.file_type()?.is_dir()) {
            all.push(n);
        }
    }
    all.sort();
    Ok(all)
}

fn is_name(n: &str) -> bool {
    !n.starts_with('.') && matches!(n.parse(), Ok(VersionAsk::Exact(_)))
}

/// Every file under `at`, by its path within it. A link, or anything that is neither file nor folder, is refused.
fn walk(at: &Path, within: &str, all: &mut BTreeMap<String, u64>) -> Result<(), SourceError> {
    for e in std::fs::read_dir(at).map_err(other)? {
        let e = e.map_err(other)?;
        let name = e.file_name();
        let name = name.to_str().unwrap_or("\\");
        let path = format!("{within}{name}");
        check_model_path(&path)?;
        let kind = e.file_type().map_err(other)?;
        if kind.is_dir() {
            walk(&e.path(), &format!("{path}/"), all)?;
        } else if kind.is_file() {
            all.insert(path, e.metadata().map_err(other)?.len());
        } else {
            return Err(SourceError::Unusable(format!("{path}: a link or no file")));
        }
    }
    Ok(())
}

impl Folder {
    pub fn new(root: &Path) -> Result<Self, SourceError> {
        let root = root
            .canonicalize()
            .map_err(|e| SourceError::Settings(format!("{}: {e}", root.display())))?;
        Ok(Self { root })
    }

    /// The names of the models. An empty folder is no answer: a disk that is not mounted looks the same.
    fn names(&self) -> Result<Vec<String>, SourceError> {
        let mut all = std::fs::read_dir(&self.root).map_err(other)?;
        if all.next().is_none() {
            return Err(SourceError::Other(format!(
                "{} is empty: is its disk mounted?",
                self.root.display()
            )));
        }
        folders(&self.root).map_err(other)
    }

    fn at(&self, name: &str, version: &str) -> Result<PathBuf, SourceError> {
        let gone = || SourceError::NotThere(format!("{name} {version}"));
        if !is_name(name) || !is_name(version) {
            return Err(gone());
        }
        self.names()?;
        let mut at = self.root.clone();
        for n in [name, version] {
            at.push(n);
            // a link leads out of the folder
            match at.symlink_metadata() {
                Ok(m) if m.is_dir() => {}
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(other(e)),
                _ => return Err(gone()),
            }
        }
        Ok(at)
    }

    fn whole(&self, name: &str, version: &str) -> Result<Vec<ModelFile>, SourceError> {
        let no = |w: String| Err(SourceError::Unusable(w));
        let at = self.at(name, version)?;
        let mut there = BTreeMap::new();
        walk(&at, "", &mut there)?;
        if there.remove(SUMS).is_none() {
            return no(format!("it has no {SUMS}"));
        }
        let sums = std::fs::read_to_string(at.join(SUMS)).map_err(other)?;
        let mut files = Vec::new();
        for (n, line) in sums.lines().enumerate() {
            let split = line.split_once(' ').filter(|(h, _)| h.len() == 64);
            let Some((sha, path)) = split else {
                return no(format!("{SUMS}, line {}: not `<sha256>  <file>`", n + 1));
            };
            // the second character says text or binary
            let path = path.strip_prefix([' ', '*']).unwrap_or(path);
            let Some(size) = there.remove(path) else {
                return no(format!("{path} stands in {SUMS} and is not there"));
            };
            files.push(ModelFile {
                path: path.into(),
                size,
                sha256: Some(sha.to_lowercase()),
            });
        }
        if let Some(p) = there.keys().next() {
            return no(format!("{p} is not in {SUMS}"));
        }
        Ok(files)
    }

    fn model(&self, name: &str, version: &str) -> Result<ModelVersion, SourceError> {
        let files = self.whole(name, version)?;
        Ok(ModelVersion {
            source: self.id().into(),
            name: name.into(),
            version: version.into(),
            ready: true,
            aliases: vec![],
            facts: ModelFacts {
                size_bytes: Some(files.iter().map(|f| f.size).sum()),
                ..Default::default()
            },
            measures: vec![],
            created: None,
            whole: true,
        })
    }
}

#[async_trait]
impl ModelSource for Folder {
    fn id(&self) -> &str {
        "folder"
    }

    async fn list(&self) -> Result<ModelListing, SourceError> {
        let (mut models, mut problems) = (vec![], vec![]);
        for name in self.names()? {
            let versions = folders(&self.root.join(&name)).unwrap_or_else(|e| {
                problems.push(Problem {
                    what: name.clone(),
                    why: e.to_string(),
                    kind: Kind::Unread,
                });
                vec![]
            });
            for version in versions {
                match self.model(&name, &version) {
                    Ok(m) => models.push(m),
                    Err(e) => problems.push(Problem {
                        what: format!("{name} {version}"),
                        why: e.to_string(),
                        kind: e.kind(),
                    }),
                }
            }
        }
        Ok(ModelListing { models, problems })
    }

    async fn resolve(&self, name: &str, ask: &VersionAsk) -> Result<ModelVersion, SourceError> {
        match ask {
            VersionAsk::Exact(v) => self.model(name, v),
            VersionAsk::Alias(_) => Err(SourceError::NotThere(format!("{name} {ask}"))),
        }
    }

    async fn files(&self, m: &ModelVersion) -> Result<Vec<ModelFile>, SourceError> {
        self.whole(&m.name, &m.version)
    }

    async fn read(
        &self,
        m: &ModelVersion,
        f: &ModelFile,
        from: u64,
    ) -> Result<ByteStream, SourceError> {
        let path = &f.path;
        // only what the sums name, so no link and nothing outside
        if !self
            .whole(&m.name, &m.version)?
            .iter()
            .any(|f| f.path == *path)
        {
            return Err(SourceError::NotThere(format!("{} {}", m.name, m.version)));
        }
        let want = f
            .size
            .checked_sub(from)
            .ok_or_else(|| SourceError::Other(format!("{path} has only {} bytes", f.size)))?;
        let at = self.at(&m.name, &m.version)?.join(path);
        let mut file = tokio::fs::File::open(at).await.map_err(other)?;
        file.seek(std::io::SeekFrom::Start(from))
            .await
            .map_err(other)?;
        let read = futures_util::stream::try_unfold(file, |mut f| async move {
            let mut b = bytes::BytesMut::with_capacity(PIECE);
            let n = f.read_buf(&mut b).await.map_err(other)?;
            Ok((n > 0).then(|| (b.freeze(), f)))
        });
        Ok(exactly(Box::pin(read), 0, want))
    }
}
