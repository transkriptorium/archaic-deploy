//! Models of an MLflow registry, over its REST API. Files come through MLflow, whatever store is behind it: from the run
//! that made them, or from a logged model (`models:/m-...`, how MLflow 3 registers). The address a version calls its
//! `source` is read, never called.

use std::collections::HashMap;
use std::time::Duration;

use archaic_deploy_core::{
    Fact, Measure, ModelFacts, ModelFile, ModelVersion, Said, VersionAsk, check_model_path, clean,
};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use reqwest::StatusCode;
use reqwest::header::RANGE;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::{Account, ByteStream, ModelListing, ModelSource, Problem, SourceError, http};

/// Versions whose run and files are looked at at once.
const AT_ONCE: usize = 8;
/// The most pages of one list, at up to 1000 a page.
const MAX_PAGES: usize = 50;
/// The most files and folders of one model.
const MAX_FILES: usize = 10_000;
/// The most measures shown of one model.
const MAX_MEASURES: usize = 50;
/// The tags in which a model says what it is.
const TAGS: &str = "archaic.";

#[derive(Debug, Clone)]
pub struct MlflowCfg {
    /// `https://mlflow.example`, with a path if it has one.
    pub url: Url,
    pub account: Option<Account>,
    /// Allows an account over plain http: only for tests and a server on the same machine or a closed network.
    pub plain_http: bool,
    /// How long the whole list may take, and any other question.
    pub timeout: Duration,
}

impl MlflowCfg {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            account: None,
            plain_http: false,
            timeout: Duration::from_secs(120),
        }
    }
}

pub struct Mlflow {
    http: reqwest::Client,
    cfg: MlflowCfg,
}

type R<T> = Result<T, SourceError>;

#[derive(Deserialize)]
struct Tag {
    key: String,
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
struct Model {
    name: String,
    #[serde(default)]
    tags: Vec<Tag>,
    #[serde(default)]
    aliases: Vec<Alias>,
}

#[derive(Deserialize)]
struct Alias {
    alias: String,
    version: Value,
}

#[derive(Deserialize)]
struct Version {
    name: String,
    version: Value,
    #[serde(default)]
    creation_timestamp: Option<u64>,
    #[serde(default)]
    source: String,
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    tags: Vec<Tag>,
}

#[derive(Deserialize)]
struct Run {
    info: Info,
    #[serde(default)]
    data: Data,
}

#[derive(Deserialize)]
struct Info {
    artifact_uri: String,
}

#[derive(Default, Deserialize)]
struct Data {
    #[serde(default)]
    metrics: Vec<Metric>,
}

#[derive(Deserialize)]
struct Metric {
    key: String,
    /// A number, or the text `NaN` or `Infinity`.
    value: Value,
}

/// Where a version's files are.
enum Place {
    Run { id: String, folder: String },
    Logged { id: String },
}

/// A number or a text, as MLflow's servers differ in it.
fn word(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

/// It can be shown as it is, and asked for within a filter.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 250
        && clean(name, 250) == name
        && !name.contains(['\'', '"', '`', '\\'])
}

fn is_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn unusable<T>(w: &str) -> R<T> {
    Err(SourceError::Unusable(w.into()))
}

impl Mlflow {
    pub fn new(cfg: MlflowCfg) -> R<Self> {
        let no = |w: &str| Err(SourceError::Settings(w.into()));
        match cfg.url.scheme() {
            "https" => {}
            "http" if cfg.plain_http || cfg.account.is_none() => {}
            "http" => {
                return no("an account is not sent over plain http unless `plain_http` says so");
            }
            _ => return no("the address is https or http"),
        }
        if !cfg.url.username().is_empty() || cfg.url.password().is_some() {
            return no("the account does not belong in the address");
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            // of silence: a big file may take as long as it needs
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| SourceError::Settings(e.to_string()))?;
        Ok(Self { http, cfg })
    }

    async fn in_time<T>(&self, f: impl Future<Output = R<T>> + Send) -> R<T> {
        let r = tokio::time::timeout(self.cfg.timeout, f).await;
        r.unwrap_or(Err(SourceError::Silent))
    }

    /// `path` under the server's address, with this query.
    fn ask(&self, path: &str, query: &[(&str, &str)]) -> reqwest::RequestBuilder {
        let mut url = self.cfg.url.clone();
        let base = url.path().trim_end_matches('/').to_owned();
        url.set_path(&format!("{base}/{path}"));
        url.query_pairs_mut().extend_pairs(query);
        let r = self.http.get(url);
        match &self.cfg.account {
            Some(a) => r.basic_auth(&a.user, Some(&a.password)),
            None => r,
        }
    }

    /// The answer to a question, or why there is none; `NotThere` names nothing yet.
    async fn send(&self, r: reqwest::RequestBuilder) -> R<reqwest::Response> {
        let r = r.send().await;
        let r = r.map_err(|e| SourceError::Other(http::text(e)))?;
        match r.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(SourceError::Refused),
            StatusCode::NOT_FOUND => Err(SourceError::NotThere(String::new())),
            s if s.is_redirection() => Err(SourceError::Other(
                "MLflow sends us to another address, which is not followed".into(),
            )),
            s if !s.is_success() => {
                Err(SourceError::Other(format!("MLflow answers {}", s.as_u16())))
            }
            _ => Ok(r),
        }
    }

    async fn api<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> R<T> {
        let r = self.ask(&format!("api/2.0/mlflow/{path}"), query);
        let r = self.send(r.timeout(Duration::from_secs(10))).await?;
        let b = http::body(r).await.map_err(|e| {
            SourceError::Other(match e {
                http::Cut::TooBig => "an answer is too big to be read".into(),
                http::Cut::Gone(w) => w,
            })
        })?;
        serde_json::from_slice(&b)
            .map_err(|e| SourceError::Other(clean(&format!("not what was expected: {e}"), 200)))
    }

    /// Every page of a list; MLflow leaves an empty one out.
    async fn pages<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        key: &str,
        query: &[(&str, &str)],
    ) -> R<Vec<T>> {
        let (mut all, mut token) = (Vec::new(), String::new());
        for _ in 0..MAX_PAGES {
            let mut q = query.to_vec();
            if !token.is_empty() {
                q.push(("page_token", &token));
            }
            let mut v: Value = self.api(path, &q).await?;
            let page: Option<Vec<T>> = serde_json::from_value(v[key].take())
                .map_err(|e| SourceError::Other(clean(&format!("`{key}`: {e}"), 200)))?;
            all.extend(page.unwrap_or_default());
            token = v["next_page_token"].as_str().unwrap_or_default().into();
            if token.is_empty() {
                return Ok(all);
            }
        }
        Err(SourceError::Other(format!(
            "`{key}` has more than {MAX_PAGES} pages"
        )))
    }

    async fn run(&self, id: &str) -> R<Run> {
        #[derive(Deserialize)]
        struct Answer {
            run: Run,
        }
        let a: Answer = self.api("runs/get", &[("run_id", id)]).await?;
        Ok(a.run)
    }

    /// Where the files are, by what the version calls its source. `run` is the version's, when it has one.
    fn place(v: &Version, run: Option<&Run>) -> R<Place> {
        const NOT_OURS: &str = "its files are neither in its run nor in a logged model of MLflow";
        let of = |id: &str, folder: &str| {
            let folder = folder.trim_matches('/');
            match is_id(id) && (folder.is_empty() || check_model_path(folder).is_ok()) {
                true => Ok(Place::Run {
                    id: id.into(),
                    folder: folder.into(),
                }),
                false => unusable(NOT_OURS),
            }
        };
        if let Some(id) = v.source.strip_prefix("models:/") {
            let logged = id.starts_with("m-") && is_id(id);
            return match logged {
                true => Ok(Place::Logged { id: id.into() }),
                false => unusable(NOT_OURS),
            };
        }
        if let Some(r) = v.source.strip_prefix("runs:/") {
            let (id, folder) = r.split_once('/').unwrap_or((r, ""));
            return of(id, folder);
        }
        let root = run.map(|r| r.info.artifact_uri.trim_end_matches('/'));
        match root.and_then(|root| v.source.strip_prefix(root)) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => of(&v.run_id, rest),
            _ => unusable(NOT_OURS),
        }
    }

    async fn walk(&self, place: &Place) -> R<Vec<ModelFile>> {
        #[derive(Deserialize)]
        struct Entry {
            path: String,
            #[serde(default)]
            is_dir: bool,
            #[serde(default)]
            file_size: Option<Value>,
        }
        let base = match place {
            Place::Run { folder, .. } => folder.as_str(),
            Place::Logged { .. } => "",
        };
        let (mut open, mut files, mut seen) = (vec![base.to_owned()], Vec::new(), 0);
        while let Some(at) = open.pop() {
            let entries: Vec<Entry> = match place {
                Place::Run { id, .. } => {
                    let q = [("run_id", id.as_str()), ("path", &at)];
                    self.pages("artifacts/list", "files", &q).await?
                }
                Place::Logged { id } => {
                    let q = [("artifact_directory_path", at.as_str())];
                    let path = format!("logged-models/{id}/artifacts/directories");
                    self.pages(&path, "files", &q).await?
                }
            };
            let under = |p: &str, dir: &str| -> Option<String> {
                match dir {
                    "" => Some(p.to_owned()),
                    d => p.strip_prefix(d)?.strip_prefix('/').map(str::to_owned),
                }
            };
            for e in entries {
                seen += 1;
                if seen > MAX_FILES {
                    return unusable("it has more than 10000 files");
                }
                // always deeper, so a folder that lists itself ends too
                let deeper = under(&e.path, &at).is_some_and(|p| !p.is_empty());
                let own = under(&e.path, base).filter(|_| deeper);
                let own = own.ok_or_else(|| {
                    SourceError::Unusable("MLflow lists a file outside of the model".into())
                })?;
                check_model_path(&own)?;
                if e.is_dir {
                    open.push(e.path);
                    continue;
                }
                // a number, or a text as some servers write an int64
                let size = e.file_size.and_then(|s| word(&s).parse().ok());
                let size = size.ok_or_else(|| {
                    SourceError::Unusable(format!("{own}: MLflow does not say its size"))
                })?;
                files.push(ModelFile {
                    path: own,
                    size,
                    sha256: None,
                });
            }
        }
        match files.is_empty() {
            true => unusable("it has no files"),
            false => Ok(files),
        }
    }

    /// What is known of a version; the second part is what could not be read of it.
    async fn whole(&self, v: &Version, m: Option<&Model>) -> (ModelVersion, Option<SourceError>) {
        let version = word(&v.version);
        let mut failed = None;
        let mut run = None;
        if is_id(&v.run_id) {
            match self.run(&v.run_id).await {
                Ok(r) => run = Some(r),
                // deleted since: the model is still there
                Err(SourceError::NotThere(_)) => {}
                Err(e) => failed = Some(e),
            }
        }
        // what cannot be used is said when somebody asks for its files
        let size = match Self::place(v, run.as_ref()) {
            Ok(p) => match self.walk(&p).await {
                Ok(f) => Some(f.iter().map(|f| f.size).fold(0, u64::saturating_add)),
                Err(SourceError::Unusable(_) | SourceError::NotThere(_)) => None,
                Err(e) => {
                    failed.get_or_insert(e);
                    None
                }
            },
            Err(_) => None,
        };
        let model_tags = m.map(|m| m.tags.as_slice()).unwrap_or_default();
        let tag = |key: &str| {
            let of = |tags: &[Tag]| {
                let mut own = tags
                    .iter()
                    .filter(|t| t.key.strip_prefix(TAGS) == Some(key));
                own.find_map(|t| Fact::new(&t.value, Said::Tag))
            };
            of(&v.tags).or_else(|| of(model_tags))
        };
        let metrics = run.iter().flat_map(|r| &r.data.metrics);
        let mut measures: Vec<Measure> = metrics
            .filter_map(|m| {
                let value = m.value.as_f64()?;
                let name = clean(&m.key, 100);
                Some(Measure { name, value })
            })
            .collect();
        measures.sort_by(|a, b| a.name.cmp(&b.name));
        measures.truncate(MAX_MEASURES);
        let aliases = m.iter().flat_map(|m| &m.aliases);
        let mut aliases: Vec<String> = aliases
            .filter(|a| word(&a.version) == version)
            .filter(|a| matches!(format!("@{}", a.alias).parse(), Ok(VersionAsk::Alias(_))))
            .map(|a| a.alias.clone())
            .collect();
        aliases.sort();
        let model = ModelVersion {
            source: self.id().into(),
            name: v.name.clone(),
            aliases,
            facts: ModelFacts {
                task: tag("task"),
                format: tag("format"),
                architecture: tag("architecture"),
                licence: tag("licence"),
                commercial: tag("commercial"),
                data: tag("data"),
                size_bytes: size,
            },
            measures,
            created: v.creation_timestamp.map(|ms| ms / 1000),
            version,
        };
        (model, failed)
    }

    async fn version(&self, name: &str, version: &str) -> R<Version> {
        #[derive(Deserialize)]
        struct Answer {
            model_version: Version,
        }
        let q = [("name", name), ("version", version)];
        let a: Answer = self.api("model-versions/get", &q).await?;
        Ok(a.model_version)
    }

    async fn asked(&self, name: &str, ask: &VersionAsk) -> R<ModelVersion> {
        #[derive(Deserialize)]
        struct Named {
            registered_model: Model,
        }
        let gone = || SourceError::NotThere(format!("{} {ask}", clean(name, 100)));
        let named = |e| match e {
            SourceError::NotThere(_) => gone(),
            e => e,
        };
        if !plain(name) {
            return Err(gone());
        }
        let m: Named = self
            .api("registered-models/get", &[("name", name)])
            .await
            .map_err(named)?;
        let m = m.registered_model;
        let version = match ask {
            VersionAsk::Exact(v) => v.clone(),
            // MLflow keeps this word for the highest version
            VersionAsk::Alias(a) if a == "latest" => {
                let filter = format!("name='{name}'");
                let q = [("filter", filter.as_str()), ("max_results", "1000")];
                let all: Vec<Version> = self
                    .pages("model-versions/search", "model_versions", &q)
                    .await?;
                let highest = all
                    .iter()
                    .filter_map(|v| word(&v.version).parse::<u64>().ok())
                    .max();
                highest.ok_or_else(gone)?.to_string()
            }
            VersionAsk::Alias(a) => {
                let of = m.aliases.iter().find(|x| x.alias == *a);
                word(&of.ok_or_else(gone)?.version)
            }
        };
        let v = self.version(name, &version).await.map_err(named)?;
        if v.status != "READY" {
            return unusable("MLflow says that it is not ready");
        }
        let (model, failed) = self.whole(&v, Some(&m)).await;
        match failed {
            Some(e) => Err(e),
            None => Ok(model),
        }
    }

    async fn place_of(&self, m: &ModelVersion) -> R<Place> {
        let v = self.version(&m.name, &m.version).await;
        let v = v.map_err(|e| match e {
            SourceError::NotThere(_) => SourceError::NotThere(format!("{} {}", m.name, m.version)),
            e => e,
        })?;
        let by_run = !v.source.starts_with("models:/") && !v.source.starts_with("runs:/");
        let run = match by_run && is_id(&v.run_id) {
            true => Some(self.run(&v.run_id).await?),
            false => None,
        };
        Self::place(&v, run.as_ref())
    }
}

#[async_trait]
impl ModelSource for Mlflow {
    fn id(&self) -> &str {
        "mlflow"
    }

    // shortcut: a few questions per version each time; keep what is known by version when a registry has thousands
    async fn list(&self) -> R<ModelListing> {
        self.in_time(async {
            let many = [("max_results", "1000")];
            let models: Vec<Model> = self
                .pages("registered-models/search", "registered_models", &many)
                .await?;
            let models: HashMap<&str, &Model> =
                models.iter().map(|m| (m.name.as_str(), m)).collect();
            let versions: Vec<Version> = self
                .pages("model-versions/search", "model_versions", &many)
                .await?;
            let mut problems = Vec::new();
            let (fine, odd): (Vec<_>, Vec<_>) = versions.iter().partition(|v| {
                plain(&v.name) && matches!(word(&v.version).parse(), Ok(VersionAsk::Exact(_)))
            });
            problems.extend(odd.iter().map(|v| Problem {
                what: clean(&v.name, 100),
                why: "its name or version holds characters that are not read".into(),
            }));
            let asks = fine
                .into_iter()
                .map(|v| self.whole(v, models.get(v.name.as_str()).copied()));
            // a list of its own, or the compiler cannot tell how long each lives
            let asks: Vec<_> = asks.collect();
            let read: Vec<_> = stream::iter(asks).buffered(AT_ONCE).collect().await;
            let mut models = Vec::new();
            for (m, failed) in read {
                if let Some(e) = failed {
                    problems.push(Problem {
                        what: format!("{} {}", m.name, m.version),
                        why: e.to_string(),
                    });
                }
                models.push(m);
            }
            let number = |m: &ModelVersion| m.version.parse::<u64>().ok();
            models.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| number(b).cmp(&number(a))));
            Ok(ModelListing { models, problems })
        })
        .await
    }

    async fn resolve(&self, name: &str, ask: &VersionAsk) -> R<ModelVersion> {
        self.in_time(self.asked(name, ask)).await
    }

    async fn files(&self, m: &ModelVersion) -> R<Vec<ModelFile>> {
        self.in_time(async { self.walk(&self.place_of(m).await?).await })
            .await
    }

    async fn read(&self, m: &ModelVersion, path: &str, from: u64) -> R<ByteStream> {
        check_model_path(path)?;
        let r = self
            .in_time(async {
                let r = match self.place_of(m).await? {
                    Place::Run { id, folder } => {
                        let path = match folder.as_str() {
                            "" => path.to_owned(),
                            f => format!("{f}/{path}"),
                        };
                        self.ask("get-artifact", &[("run_uuid", &id), ("path", &path)])
                    }
                    Place::Logged { id } => self.ask(
                        &format!("ajax-api/2.0/mlflow/logged-models/{id}/artifacts/files"),
                        &[("artifact_file_path", path)],
                    ),
                };
                let r = match from {
                    0 => r,
                    n => r.header(RANGE, format!("bytes={n}-")),
                };
                self.send(r).await.map_err(|e| match e {
                    SourceError::NotThere(_) => {
                        SourceError::NotThere(format!("{} {}: {path}", m.name, m.version))
                    }
                    e => e,
                })
            })
            .await?;
        // a server may send the whole file all the same
        let skip = match r.status() {
            StatusCode::PARTIAL_CONTENT => 0,
            _ => from,
        };
        Ok(Box::pin(stream::try_unfold(
            (r, skip),
            |(mut r, mut skip)| async move {
                loop {
                    let c = r
                        .chunk()
                        .await
                        .map_err(|e| SourceError::Other(http::text(e)))?;
                    let Some(mut c) = c else { return Ok(None) };
                    let cut = skip.min(c.len() as u64);
                    skip -= cut;
                    let rest: Bytes = c.split_off(cut as usize);
                    if !rest.is_empty() {
                        return Ok(Some((rest, (r, skip))));
                    }
                }
            },
        )))
    }
}
