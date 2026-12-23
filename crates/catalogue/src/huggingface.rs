//! Models of the Hugging Face Hub: only those the settings name, each pinned by its commit. The Hub is not searched, it is
//! no catalogue of ours. A commit does not change, so each is asked for once.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use archaic_deploy_core::{
    Fact, ModelFacts, ModelFile, ModelVersion, Said, VersionAsk, check_model_path, clean,
};
use async_trait::async_trait;
use futures_util::stream;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, LINK, LOCATION, RANGE};
use serde_json::Value;
use url::Url;

use crate::{
    ByteStream, ModelListing, ModelSource, Problem, SourceError, Token, http, source::rest_of,
};

const MAX_PAGES: usize = 50;
const MAX_FILES: usize = 10_000;
/// A small file goes from the Hub to its cache, a big one to its content hosts.
const MAX_REDIRECTS: usize = 5;

/// A model and the commit it is pinned by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HfModel {
    /// `organisation/name`.
    pub name: String,
    /// All 40 digits: a branch or a tag can move.
    pub commit: String,
}

#[derive(Debug, Clone)]
pub struct HfCfg {
    pub url: Url,
    pub token: Option<Token>,
    pub models: Vec<HfModel>,
    /// Where the Hub may send us for a file, without the token: `.hf.co` is every host below that name.
    pub file_hosts: Vec<String>,
    /// Only for tests.
    pub plain_http: bool,
    /// How long the whole list may take, and any other question.
    pub timeout: Duration,
}

impl HfCfg {
    pub fn new(models: Vec<HfModel>) -> Self {
        Self {
            url: Url::parse("https://huggingface.co").expect("a good address"),
            token: None,
            models,
            file_hosts: vec![".hf.co".into()],
            plain_http: false,
            timeout: Duration::from_secs(120),
        }
    }

    pub fn may_fetch_from(&self, u: &Url) -> bool {
        let host = u.host_str().unwrap_or_default();
        let listed = |h: &String| match h.starts_with('.') {
            true => host.ends_with(h.as_str()),
            false => host == h,
        };
        (u.scheme() == "https" || self.plain_http) && self.file_hosts.iter().any(listed)
    }
}

type R<T> = Result<T, SourceError>;

pub struct HuggingFace {
    http: reqwest::Client,
    cfg: HfCfg,
    known: Mutex<HashMap<HfModel, (ModelVersion, Vec<ModelFile>)>>,
}

fn is_name(n: &str) -> bool {
    let word = |w: &str| {
        w.starts_with(|c: char| c.is_ascii_alphanumeric())
            && w.len() <= 100
            && w.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    n.split_once('/').is_some_and(|(a, b)| word(a) && word(b))
}

fn is_commit(c: &str) -> bool {
    c.len() == 40 && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn other<T>(w: impl Into<String>) -> R<T> {
    Err(SourceError::Other(w.into()))
}

/// What the weights are, by the best of them that is there.
fn format_of(files: &[ModelFile]) -> Option<&'static str> {
    [
        (".safetensors", "safetensors"),
        (".gguf", "gguf"),
        (".bin", "torch"),
        (".pt", "torch"),
        (".pth", "torch"),
        (".onnx", "onnx"),
    ]
    .into_iter()
    .find(|(end, _)| files.iter().any(|f| f.path.ends_with(end)))
    .map(|(_, format)| format)
}

/// A text, or several.
fn texts(v: &Value) -> Option<String> {
    match v {
        Value::Array(all) => {
            let all: Vec<&str> = all.iter().filter_map(Value::as_str).collect();
            (!all.is_empty()).then(|| all.join(", "))
        }
        v => v.as_str().map(str::to_owned),
    }
}

fn licence_of(card: &Value) -> Option<String> {
    let said = &card["cardData"];
    let tags = card["tags"].as_array().into_iter().flatten();
    let mut tags = tags.filter_map(|t| t.as_str()?.strip_prefix("license:"));
    let l = texts(&said["license"]).or_else(|| tags.next().map(str::to_owned));
    match l.as_deref() {
        // a licence of their own, by the name they give it
        Some("other") => texts(&said["license_name"]).or(l),
        _ => l,
    }
}

impl HuggingFace {
    pub fn new(cfg: HfCfg) -> R<Self> {
        let no = |w: String| Err(SourceError::Settings(w));
        if cfg.url.scheme() != "https" && !cfg.plain_http {
            return no("the address is https".into());
        }
        let mut seen = HashSet::new();
        for m in &cfg.models {
            let HfModel { name, commit } = m;
            if !is_name(name) {
                return no(format!("{name}: a model is `organisation/name`"));
            }
            if !is_commit(commit) {
                return no(format!(
                    "{name}: a commit is its 40 digits; a branch or a tag can move"
                ));
            }
            if !seen.insert(m) {
                return no(format!("{name} stands twice with the same commit"));
            }
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            // of silence: a big file may take as long as it needs
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| SourceError::Settings(e.to_string()))?;
        let known = Mutex::default();
        Ok(Self { http, cfg, known })
    }

    async fn in_time<T>(&self, f: impl Future<Output = R<T>> + Send) -> R<T> {
        let r = tokio::time::timeout(self.cfg.timeout, f).await;
        r.unwrap_or(Err(SourceError::Silent))
    }

    /// The token goes to the Hub and nowhere else.
    fn get(&self, url: Url) -> reqwest::RequestBuilder {
        let own = url.origin() == self.cfg.url.origin();
        let r = self.http.get(url);
        match (&self.cfg.token, own) {
            (Some(t), true) => r.bearer_auth(&t.0),
            _ => r,
        }
    }

    fn at(&self, parts: &[&str]) -> Url {
        let mut u = self.cfg.url.clone();
        let mut path = u.path_segments_mut().expect("https has a path");
        path.pop_if_empty();
        path.extend(parts.iter().flat_map(|p| p.split('/')));
        drop(path);
        u
    }

    async fn json(&self, url: Url) -> R<(HeaderMap, Value)> {
        let r = self.get(url).timeout(Duration::from_secs(10)).send().await;
        let r = r.map_err(|e| SourceError::Other(http::text(e)))?;
        match r.status() {
            s if s.is_success() => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => {
                return Err(SourceError::NotThere(
                    "not there, or not open to this account".into(),
                ));
            }
            s => return other(format!("the Hub answers {}", s.as_u16())),
        }
        let head = r.headers().clone();
        let b = http::body(r).await.map_err(|e| match e {
            http::Cut::TooBig => SourceError::Other("an answer is too big to be read".into()),
            http::Cut::Gone(w) => SourceError::Other(w),
        })?;
        let v = serde_json::from_slice(&b)
            .map_err(|e| SourceError::Other(clean(&format!("not what was expected: {e}"), 200)))?;
        Ok((head, v))
    }

    async fn tree(&self, m: &HfModel) -> R<Vec<ModelFile>> {
        let mut url = self.at(&["api/models", &m.name, "tree", &m.commit]);
        url.set_query(Some("recursive=true"));
        let mut files = Vec::new();
        for _ in 0..MAX_PAGES {
            let (head, v) = self.json(url.clone()).await?;
            let odd = || SourceError::Unusable("the Hub lists something that is no file".into());
            for e in v.as_array().ok_or_else(odd)? {
                match e["type"].as_str().ok_or_else(odd)? {
                    "directory" => continue,
                    "file" => {}
                    _ => return Err(odd()),
                }
                let path = e["path"].as_str().ok_or_else(odd)?;
                check_model_path(path)?;
                files.push(ModelFile {
                    path: path.into(),
                    size: e["size"].as_u64().ok_or_else(odd)?,
                    // a small file has only git's own sum, which is another
                    sha256: e["lfs"]["oid"].as_str().map(str::to_owned),
                });
                if files.len() > MAX_FILES {
                    return Err(SourceError::Unusable(format!(
                        "it has more than {MAX_FILES} files"
                    )));
                }
            }
            let next = head.get(LINK).and_then(|v| v.to_str().ok());
            let next = next.and_then(|l| l.split_once('<')?.1.split('>').next());
            let Some(next) = next.and_then(|n| url.join(n).ok()) else {
                return match files.is_empty() {
                    true => Err(SourceError::Unusable("it has no files".into())),
                    false => Ok(files),
                };
            };
            if next.origin() != self.cfg.url.origin() {
                return Err(SourceError::Unusable(
                    "its next page is on another host".into(),
                ));
            }
            url = next;
        }
        Err(SourceError::Unusable(format!(
            "its files fill more than {MAX_PAGES} pages"
        )))
    }

    async fn look(&self, m: &HfModel) -> R<(ModelVersion, Vec<ModelFile>)> {
        let known = |s: &Self| {
            let k = s.known.lock().unwrap_or_else(PoisonError::into_inner);
            k.get(m).cloned()
        };
        if let Some(k) = known(self) {
            return Ok(k);
        }
        let url = self.at(&["api/models", &m.name, "revision", &m.commit]);
        let (_, card) = self.json(url).await?;
        if card["sha"].as_str() != Some(&m.commit) {
            return Err(SourceError::Unusable(
                "the Hub answers for another commit".into(),
            ));
        }
        let files = self.tree(m).await?;
        let fact = |v: Option<String>| v.and_then(|v| Fact::new(&v, Said::Card));
        let facts = ModelFacts {
            task: fact(texts(&card["pipeline_tag"])),
            format: format_of(&files).and_then(|f| Fact::new(f, Said::Files)),
            architecture: fact(
                card["config"]["architectures"][0]
                    .as_str()
                    .map(str::to_owned),
            ),
            licence: fact(licence_of(&card)),
            size_bytes: Some(files.iter().map(|f| f.size).fold(0, u64::saturating_add)),
            ..Default::default()
        };
        let v = ModelVersion {
            source: self.id().into(),
            name: m.name.clone(),
            version: m.commit.clone(),
            ready: true,
            aliases: vec![],
            facts,
            measures: vec![],
            created: None,
        };
        let mut k = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        k.insert(m.clone(), (v.clone(), files.clone()));
        Ok((v, files))
    }

    fn named(&self, name: &str, commit: &str) -> R<&HfModel> {
        let mut all = self.cfg.models.iter();
        let m = all.find(|m| m.name == name && m.commit == commit);
        m.ok_or_else(|| {
            SourceError::NotThere(format!(
                "{} {}, which the settings do not name",
                clean(name, 100),
                clean(commit, 60)
            ))
        })
    }

    /// Follows the Hub to where it keeps a file, as far as the list of hosts goes.
    async fn fetch(&self, mut url: Url, from: u64) -> R<reqwest::Response> {
        for _ in 0..MAX_REDIRECTS {
            let r = self.get(url.clone());
            let r = match from {
                0 => r,
                n => r.header(RANGE, format!("bytes={n}-")),
            };
            let r = r.send().await;
            let r = r.map_err(|e| SourceError::Other(http::text(e)))?;
            if !r.status().is_redirection() {
                return Ok(r);
            }
            let to = r.headers().get(LOCATION).and_then(|v| v.to_str().ok());
            let Some(to) = to.and_then(|t| url.join(t).ok()) else {
                return other("the Hub sends us on without saying where");
            };
            if to.origin() != self.cfg.url.origin() && !self.cfg.may_fetch_from(&to) {
                // the rest of the address may be a key to the file
                let host = clean(to.host_str().unwrap_or_default(), 100);
                return other(format!(
                    "the Hub sends us to {host} for it, which is not on the list of file hosts"
                ));
            }
            url = to;
        }
        other("the Hub sends us on and on")
    }
}

#[async_trait]
impl ModelSource for HuggingFace {
    fn id(&self) -> &str {
        "huggingface"
    }

    async fn list(&self) -> R<ModelListing> {
        let deadline = tokio::time::Instant::now() + self.cfg.timeout;
        let (mut models, mut problems, mut trouble) = (vec![], vec![], None);
        for m in &self.cfg.models {
            let r = tokio::time::timeout_at(deadline, self.look(m)).await;
            match r.unwrap_or(Err(SourceError::Silent)) {
                Ok((v, _)) => models.push(v),
                Err(e) => {
                    problems.push(Problem {
                        what: m.name.clone(),
                        why: match &e {
                            SourceError::NotThere(w) => w.clone(),
                            e => e.to_string(),
                        },
                    });
                    if matches!(e, SourceError::Silent | SourceError::Other(_)) {
                        trouble.get_or_insert(e);
                    }
                }
            }
        }
        match trouble {
            // it is the Hub and not the models
            Some(e) if models.is_empty() => Err(e),
            _ => Ok(ModelListing { models, problems }),
        }
    }

    async fn resolve(&self, name: &str, ask: &VersionAsk) -> R<ModelVersion> {
        let m = match ask {
            VersionAsk::Exact(c) => self.named(name, c)?,
            VersionAsk::Alias(_) => {
                return Err(SourceError::NotThere(format!(
                    "{} {ask}: a model of the Hub is pinned by its commit",
                    clean(name, 100)
                )));
            }
        };
        self.in_time(async { Ok(self.look(m).await?.0) }).await
    }

    async fn files(&self, m: &ModelVersion) -> R<Vec<ModelFile>> {
        let m = self.named(&m.name, &m.version)?;
        self.in_time(async { Ok(self.look(m).await?.1) }).await
    }

    async fn read(&self, m: &ModelVersion, f: &ModelFile, from: u64) -> R<ByteStream> {
        let m = self.named(&m.name, &m.version)?;
        check_model_path(&f.path)?;
        if from > 0 && from == f.size {
            // no server gives a part that is empty
            return Ok(Box::pin(stream::empty()));
        }
        let url = self.at(&[&m.name, "resolve", &m.commit, &f.path]);
        let r = self.in_time(self.fetch(url, from)).await?;
        let code = r
            .headers()
            .get("x-error-code")
            .and_then(|v| v.to_str().ok());
        match r.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => match code {
                Some("GatedRepo") => Err(SourceError::Unusable(format!(
                    "{}: its authors ask that their terms are accepted first, on the Hub, by the account whose token the settings name",
                    m.name
                ))),
                _ => Err(SourceError::Refused),
            },
            StatusCode::NOT_FOUND => Err(SourceError::NotThere(format!("{} {}", m.name, f.path))),
            s if !s.is_success() => other(format!("the Hub answers {}", s.as_u16())),
            _ => rest_of(r, f, from),
        }
    }
}
