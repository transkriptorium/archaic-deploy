//! Models of an MLflow registry, over its REST API. Files come through MLflow, whatever store is behind it: from the run
//! that made them, or from a logged model (`models:/m-...`, how MLflow 3 registers). The address a version calls its
//! `source` is read, never called.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use archaic_deploy_core::{
    Fact, Measure, ModelFacts, ModelFile, ModelVersion, Said, VersionAsk, check_model_path, clean,
};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use reqwest::StatusCode;
use reqwest::header::RANGE;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::{
    Account, ByteStream, Kind, ModelListing, ModelSource, Problem, SourceError, http,
    source::rest_of,
};

/// Versions whose run and files are looked at at once.
const AT_ONCE: usize = 8;
/// Entries asked for at once: each may bring a long description, and an answer has its limit.
const PAGE: &str = "200";
/// The most pages of one list.
const MAX_PAGES: usize = 250;
/// The most files and folders of one model.
const MAX_FILES: usize = 10_000;
/// The most files of a model whose paths are kept with its facts.
const MAX_PATHS: usize = 500;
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
    /// Where models of ours lie besides MLflow's own store: `s3://bucket/folder`. A question for the files of a model makes MLflow
    /// connect to the place that stands in its run, whoever wrote it there: so nothing is asked about any other place.
    pub stores: Vec<String>,
}

impl MlflowCfg {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            account: None,
            plain_http: false,
            timeout: Duration::from_secs(120),
            stores: vec![],
        }
    }

    /// Whether `uri` is a place of ours.
    fn has(&self, uri: &str) -> bool {
        if uri.split('/').any(|p| p == "..") {
            return false;
        }
        let own = |u: Url| match u.scheme() {
            // without a host it is the server's own store
            "mlflow-artifacts" if u.host().is_none() => true,
            "mlflow-artifacts" | "http" | "https" => {
                u.host_str() == self.url.host_str()
                    && u.port_or_known_default() == self.url.port_or_known_default()
            }
            _ => false,
        };
        let within = |s: &String| {
            let s = s.trim_end_matches('/');
            let rest = uri.strip_prefix(s);
            !s.is_empty() && rest.is_some_and(|r| r.is_empty() || r.starts_with('/'))
        };
        Url::parse(uri).is_ok_and(own) || self.stores.iter().any(within)
    }
}

pub struct Mlflow {
    http: reqwest::Client,
    cfg: MlflowCfg,
    known: Mutex<HashMap<Which, Known>>,
    /// How often each version that is not known yet was asked for.
    tried: Mutex<HashMap<Which, u32>>,
}

type R<T> = Result<T, SourceError>;

/// The field as it should be, or as if it were not there: `null` or something odd in one field hides no model.
fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::de::DeserializeOwned,
{
    let v = Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or_default())
}

/// The entries that can be read.
fn those<T: serde::de::DeserializeOwned>(all: &[Value]) -> impl Iterator<Item = T> {
    all.iter().filter_map(|v| T::deserialize(v).ok())
}

#[derive(Deserialize)]
struct Tag {
    key: String,
    value: String,
}

#[derive(Deserialize)]
struct Model {
    name: String,
    #[serde(default, deserialize_with = "lenient")]
    tags: Vec<Value>,
    #[serde(default, deserialize_with = "lenient")]
    aliases: Vec<Value>,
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
    creation_timestamp: Value,
    #[serde(default, deserialize_with = "lenient")]
    source: String,
    #[serde(default, deserialize_with = "lenient")]
    run_id: String,
    #[serde(default, deserialize_with = "lenient")]
    status: String,
    #[serde(default, deserialize_with = "lenient")]
    tags: Vec<Value>,
}

impl Version {
    fn ready(&self) -> bool {
        self.status == "READY"
    }
}

#[derive(Deserialize)]
struct Run {
    info: Info,
    #[serde(default, deserialize_with = "lenient")]
    data: Data,
}

#[derive(Deserialize)]
struct Info {
    #[serde(default, deserialize_with = "lenient")]
    artifact_uri: String,
}

#[derive(Default, Deserialize)]
struct Data {
    #[serde(default, deserialize_with = "lenient")]
    metrics: Vec<Value>,
}

#[derive(Deserialize)]
struct Metric {
    key: String,
    /// A number, or the text `NaN` or `Infinity`.
    value: Value,
}

/// What a version's run and files say. They are of a finished run and never change, so they are asked for once.
#[derive(Clone, Default)]
struct Known {
    size: Option<u64>,
    /// Its files are not in MLflow at all, so no later reading will know their size.
    outside: bool,
    measures: Vec<Measure>,
    /// The paths of its files, unless there are many.
    paths: Option<Vec<String>>,
}

/// A version, where it says its files are, and when it was made: a name used again after it was deleted is another one.
type Which = (String, String, String, String, String);

fn which(v: &Version) -> Which {
    let (source, run) = (v.source.clone(), v.run_id.clone());
    let made = word(&v.creation_timestamp);
    (v.name.clone(), word(&v.version), source, run, made)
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

/// The id of the logged model whose files `source` says it is, when it ends in `/models/m-<id>/artifacts`. Only the id is taken from it: where the files
/// lie is asked of MLflow, and has to be one of ours (`in_our_stores`), as for every other logged model.
fn logged_at(source: &str) -> Option<&str> {
    let rest = source.trim_end_matches('/').strip_suffix("/artifacts")?;
    let (head, id) = rest.rsplit_once('/')?;
    let ok = head.ends_with("/models") && id.starts_with("m-") && is_id(id);
    (ok && !source.split('/').any(|p| p == "..")).then_some(id)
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
        let known = Mutex::default();
        Ok(Self {
            http,
            cfg,
            known,
            tried: Mutex::default(),
        })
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
        Self::good(r.map_err(|e| SourceError::Other(http::text(e)))?)
    }

    fn good(r: reqwest::Response) -> R<reqwest::Response> {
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
        let r = r.timeout(Duration::from_secs(10)).send().await;
        let r = r.map_err(|e| SourceError::Other(http::text(e)))?;
        if r.status() == StatusCode::NOT_FOUND {
            // its own word for it: a page of something in between can be a 404 too
            let b = http::body(r).await.ok();
            let v = b.and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            let own = v.is_some_and(|v| v["error_code"] == "RESOURCE_DOES_NOT_EXIST");
            return Err(match own {
                true => SourceError::NotThere(String::new()),
                false => SourceError::Other("MLflow answers 404 and not in its own words".into()),
            });
        }
        let r = Self::good(r)?;
        let b = http::body(r).await.map_err(|e| {
            SourceError::Other(match e {
                http::Cut::TooBig => "an answer is too big to be read".into(),
                http::Cut::Gone(w) => w,
            })
        })?;
        serde_json::from_slice(&b)
            .map_err(|e| SourceError::Other(clean(&format!("not what was expected: {e}"), 200)))
    }

    /// The entries of every page of a list, as they are; MLflow leaves an empty one out.
    async fn pages(&self, path: &str, key: &str, query: &[(&str, &str)]) -> R<Vec<Value>> {
        let (mut all, mut token) = (Vec::new(), String::new());
        for _ in 0..MAX_PAGES {
            let mut q = query.to_vec();
            if !token.is_empty() {
                q.push(("page_token", &token));
            }
            let mut v: serde_json::Map<String, Value> = self.api(path, &q).await?;
            match v.remove(key) {
                Some(Value::Array(page)) => all.extend(page),
                None | Some(Value::Null) => {}
                Some(_) => return Err(SourceError::Other(format!("`{key}` is no list"))),
            }
            token = v
                .get("next_page_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into();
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

    /// Where a logged model says that its files are.
    async fn logged(&self, id: &str) -> R<String> {
        #[derive(Deserialize)]
        struct Answer {
            model: Logged,
        }
        #[derive(Deserialize)]
        struct Logged {
            info: Info,
        }
        let a: Answer = self.api(&format!("logged-models/{id}"), &[]).await?;
        Ok(a.model.info.artifact_uri)
    }

    /// Before the first question about files: see `MlflowCfg::stores`.
    async fn in_our_stores(&self, place: &Place, run: Option<&Run>) -> R<()> {
        let uri = match (place, run) {
            (Place::Run { .. }, Some(r)) => r.info.artifact_uri.clone(),
            (Place::Run { id, .. }, None) => self.run(id).await?.info.artifact_uri,
            (Place::Logged { id }, _) => self.logged(id).await?,
        };
        match self.cfg.has(&uri) {
            true => Ok(()),
            false => unusable(
                "its files lie outside of MLflow's own store and of those that the settings name (`stores`), so they are not asked for",
            ),
        }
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
            if v.run_id != id {
                return unusable(
                    "its files are said to be those of a run that it does not name as its own",
                );
            }
            return of(id, folder);
        }
        // MLflow 3 gives a version that was registered from a logged model the path of that model's files: `<store>/<experiment>/models/m-<id>/artifacts`
        if let Some(id) = logged_at(&v.source) {
            return Ok(Place::Logged { id: id.into() });
        }
        let root = run.map(|r| r.info.artifact_uri.trim_end_matches('/'));
        match root.and_then(|root| v.source.strip_prefix(root)) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => of(&v.run_id, rest),
            _ => unusable(&format!(
                "{NOT_OURS}: its source is {} and its run's store is {}",
                shape(&v.source),
                root.map_or("none".to_owned(), shape)
            )),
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
            let entries = match place {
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
                let e: Entry = serde_json::from_value(e).map_err(|_| {
                    SourceError::Unusable("MLflow lists something that is no file".into())
                })?;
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
                // MLflow leaves out what is zero, as proto3 does: an empty file (`__init__.py`) has no size in its list
                let size = match &e.file_size {
                    None | Some(Value::Null) => Some(0),
                    Some(s) => word(s).parse().ok(),
                };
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

    /// What the version's run and files say; the second part is what could not be read of it.
    async fn look(&self, v: &Version) -> (Known, Option<SourceError>) {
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
        let place = match Self::place(v, run.as_ref()) {
            Ok(p) => self.in_our_stores(&p, run.as_ref()).await.map(|()| p),
            Err(e) => Err(e),
        };
        let elsewhere = matches!(place, Err(SourceError::Unusable(_)));
        let mut paths = None;
        let size = match place {
            Ok(p) => match self.walk(&p).await {
                Ok(f) => {
                    paths =
                        (f.len() <= MAX_PATHS).then(|| f.iter().map(|f| f.path.clone()).collect());
                    Some(f.iter().map(|f| f.size).fold(0, u64::saturating_add))
                }
                Err(SourceError::Unusable(_) | SourceError::NotThere(_)) => None,
                Err(e) => {
                    failed.get_or_insert(e);
                    None
                }
            },
            Err(SourceError::Unusable(_) | SourceError::NotThere(_)) => None,
            Err(e) => {
                failed.get_or_insert(e);
                None
            }
        };
        // of a run that is not there one cannot tell yet
        let outside = elsewhere && (run.is_some() || v.run_id.is_empty());
        let metrics = run.iter().flat_map(|r| those::<Metric>(&r.data.metrics));
        let mut measures: Vec<Measure> = metrics
            .filter_map(|m| {
                let value = m.value.as_f64()?;
                let name = clean(&m.key, 100);
                Some(Measure { name, value })
            })
            .collect();
        measures.sort_by(|a, b| a.name.cmp(&b.name));
        measures.truncate(MAX_MEASURES);
        (
            Known {
                size,
                outside,
                measures,
                paths,
            },
            failed,
        )
    }

    /// The version with what its tags and its model's say now.
    fn build(&self, v: &Version, m: Option<&Model>, k: Known, whole: bool) -> ModelVersion {
        let version = word(&v.version);
        let tag = |key: &str| {
            let of = |tags: &[Value], bare: bool| {
                let mut own = those::<Tag>(tags).filter(|t| match bare {
                    true => t.key.eq_ignore_ascii_case(key),
                    false => t.key.strip_prefix(TAGS) == Some(key),
                });
                own.find_map(|t| Fact::new(&t.value, Said::Tag))
            };
            let model = m.map(|m| m.tags.as_slice()).unwrap_or_default();
            let prefixed = of(&v.tags, false).or_else(|| of(model, false));
            // models were tagged `architecture` and `task` before the prefix was; the prefixed tag wins
            let bare = || of(&v.tags, true).or_else(|| of(model, true));
            prefixed.or_else(|| matches!(key, "architecture" | "task").then(bare).flatten())
        };
        let aliases = m.iter().flat_map(|m| those::<Alias>(&m.aliases));
        let mut aliases: Vec<String> = aliases
            .filter(|a| word(&a.version) == version)
            .filter(|a| matches!(format!("@{}", a.alias).parse(), Ok(VersionAsk::Alias(_))))
            .map(|a| a.alias)
            .collect();
        aliases.sort();
        ModelVersion {
            source: self.id().into(),
            name: v.name.clone(),
            ready: v.ready(),
            aliases,
            facts: ModelFacts {
                task: tag("task"),
                format: tag("format"),
                architecture: tag("architecture"),
                licence: tag("licence"),
                commercial: tag("commercial"),
                data: tag("data"),
                size_bytes: k.size,
                files: k.paths,
                ..Default::default()
            },
            measures: k.measures,
            // milliseconds, as a number or as a text
            created: word(&v.creation_timestamp)
                .parse::<u64>()
                .ok()
                .map(|ms| ms / 1000),
            version,
            whole,
        }
    }

    fn known(&self) -> MutexGuard<'_, HashMap<Which, Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The entries of a list that can be read; the others become problems.
    fn read_each<T: serde::de::DeserializeOwned>(
        all: Vec<Value>,
        what: &str,
        problems: &mut Vec<Problem>,
    ) -> Vec<T> {
        let read = |v: Value| {
            let name = clean(v["name"].as_str().unwrap_or("without a name"), 100);
            let r = serde_json::from_value(v);
            r.map_err(|e| {
                problems.push(Problem {
                    what: format!("{what} {name}"),
                    why: clean(&format!("not what was expected: {e}"), 200),
                    kind: Kind::Gone,
                })
            })
            .ok()
        };
        all.into_iter().filter_map(read).collect()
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
                let q = [("filter", filter.as_str()), ("max_results", PAGE)];
                let all = self
                    .pages("model-versions/search", "model_versions", &q)
                    .await?;
                let highest = those::<Version>(&all)
                    .filter(Version::ready)
                    .filter_map(|v| word(&v.version).parse::<u64>().ok())
                    .max();
                highest.ok_or_else(gone)?.to_string()
            }
            VersionAsk::Alias(a) => {
                let of = those::<Alias>(&m.aliases).find(|x| x.alias == *a);
                word(&of.ok_or_else(gone)?.version)
            }
        };
        let v = self.version(name, &version).await.map_err(named)?;
        if !v.ready() {
            return unusable("MLflow says that it is not ready");
        }
        match self.look(&v).await {
            (_, Some(e)) => Err(e),
            (k, None) => {
                let whole = k.size.is_some() || k.outside;
                Ok(self.build(&v, Some(&m), k, whole))
            }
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
        let place = Self::place(&v, run.as_ref())?;
        self.in_our_stores(&place, run.as_ref()).await?;
        Ok(place)
    }
}

#[async_trait]
impl ModelSource for Mlflow {
    fn id(&self) -> &str {
        "mlflow"
    }

    async fn list(&self) -> R<ModelListing> {
        let deadline = tokio::time::Instant::now() + self.cfg.timeout;
        let many = [("max_results", PAGE)];
        let (models, versions) = self
            .in_time(async {
                let m = self.pages("registered-models/search", "registered_models", &many);
                let m = m.await?;
                let v = self.pages("model-versions/search", "model_versions", &many);
                Ok((m, v.await?))
            })
            .await?;
        let mut problems = Vec::new();
        let models: Vec<Model> = Self::read_each(models, "the model", &mut problems);
        let models: HashMap<&str, &Model> = models.iter().map(|m| (m.name.as_str(), m)).collect();
        let versions: Vec<Version> = Self::read_each(versions, "a version of", &mut problems);
        let (fine, odd): (Vec<_>, Vec<_>) = versions.iter().partition(|v| {
            plain(&v.name) && matches!(word(&v.version).parse(), Ok(VersionAsk::Exact(_)))
        });
        problems.extend(odd.iter().map(|v| Problem {
            what: clean(&v.name, 100),
            why: "its name or version holds characters that are not read".into(),
            kind: Kind::Gone,
        }));
        // what is gone is forgotten, and what is new is looked at, as far as the time goes
        let there: HashSet<Which> = fine.iter().map(|v| which(v)).collect();
        self.known().retain(|w, _| there.contains(w));
        let tried = || self.tried.lock().unwrap_or_else(PoisonError::into_inner);
        tried().retain(|w, _| there.contains(w));
        let new: Vec<_> = {
            let known = self.known();
            let new = fine.iter().filter(|v| !known.contains_key(&which(v)));
            let mut new: Vec<&&Version> = new.collect();
            // those that were asked for most often in vain come last, or they would use up the time every time
            let tried = tried();
            new.sort_by_key(|v| tried.get(&which(v)).copied().unwrap_or(0));
            // a list of its own, or the compiler cannot tell how long each lives
            new.into_iter()
                .map(|v| async move {
                    let w = which(v);
                    *self
                        .tried
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .entry(w.clone())
                        .or_default() += 1;
                    (w, v.ready(), self.look(v).await)
                })
                .collect()
        };
        let mut left: BTreeSet<Which> = {
            let known = self.known();
            let all = fine.iter().map(|v| which(v));
            all.filter(|w| !known.contains_key(w)).collect()
        };
        let mut partly = HashMap::new();
        let mut looking = stream::iter(new).buffer_unordered(AT_ONCE);
        while let Ok(Some((w, ready, (k, failed)))) =
            tokio::time::timeout_at(deadline, looking.next()).await
        {
            left.remove(&w);
            match failed {
                None if ready && (k.size.is_some() || k.outside) => {
                    tried().remove(&w);
                    self.known().insert(w, k);
                }
                // its files may still be arriving, or MLflow does not know them now
                None => drop(partly.insert(w, k)),
                Some(e) => {
                    problems.push(Problem {
                        what: format!("{} {}", w.0, w.1),
                        why: e.to_string(),
                        // it is listed, and not `whole`
                        kind: Kind::Note,
                    });
                    partly.insert(w, k);
                }
            }
        }
        if !left.is_empty() {
            let some: Vec<String> = left
                .iter()
                .take(5)
                .map(|w| format!("{} {}", w.0, w.1))
                .collect();
            let more = match left.len() - some.len() {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            let left = left.len();
            problems.push(Problem {
                what: self.cfg.url.host_str().unwrap_or_default().into(),
                why: format!("{left} versions were not looked at in time, so their size and measures are not known yet: the next reading goes on with them ({}{more})", some.join(", ")),
                kind: Kind::Note,
            });
        }
        let known = self.known().clone();
        let mut models: Vec<ModelVersion> = fine
            .iter()
            .map(|v| {
                let w = which(v);
                let k = known.get(&w).or_else(|| partly.get(&w)).cloned();
                self.build(
                    v,
                    models.get(v.name.as_str()).copied(),
                    k.unwrap_or_default(),
                    known.contains_key(&w),
                )
            })
            .collect();
        let number = |m: &ModelVersion| m.version.parse::<u64>().ok();
        models.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| number(b).cmp(&number(a))));
        problems.sort_by(|a, b| a.what.cmp(&b.what));
        Ok(ModelListing { models, problems })
    }

    async fn resolve(&self, name: &str, ask: &VersionAsk) -> R<ModelVersion> {
        self.in_time(self.asked(name, ask)).await
    }

    async fn files(&self, m: &ModelVersion) -> R<Vec<ModelFile>> {
        self.in_time(async { self.walk(&self.place_of(m).await?).await })
            .await
    }

    async fn read(&self, m: &ModelVersion, f: &ModelFile, from: u64) -> R<ByteStream> {
        let path = f.path.as_str();
        check_model_path(path)?;
        if from > 0 && from == f.size {
            // no server gives a part that is empty
            return Ok(Box::pin(stream::empty()));
        }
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
        rest_of(r, f, from)
    }
}

/// How an address looks, with no name or number in it: `s3://<host>/<name>/<id>/artifacts/<name>`. For a message that says why a source is not read.
fn shape(uri: &str) -> String {
    let (scheme, rest) = uri.split_once("://").map_or(("", uri), |(s, r)| (s, r));
    let keep = |w: &str| {
        matches!(
            w,
            "artifacts" | "models" | "runs" | "mlflow-artifacts" | "model"
        )
    };
    let word = |w: &str| match w {
        w if keep(w) => w.to_owned(),
        w if w.starts_with("m-") => "m-<id>".to_owned(),
        w if w.len() >= 16 && w.bytes().all(|b| b.is_ascii_hexdigit()) => "<id>".to_owned(),
        w if !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()) => "<number>".to_owned(),
        _ => "<name>".to_owned(),
    };
    let parts: Vec<String> = rest.split('/').take(12).map(word).collect();
    let scheme: String = scheme
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(20)
        .collect();
    format!("`{scheme}:/{}`", parts.join("/"))
}
