//! Models of the Hugging Face Hub: only those the settings name, each pinned by its commit. The Hub is not searched, it is
//! no catalogue of ours. A commit does not change, so each is asked for once.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use archaic_deploy_core::{
    Fact, ModelFacts, ModelFile, ModelVersion, OwnCode, Said, VersionAsk, check_model_path, clean,
};
use async_trait::async_trait;
use aws_lc_rs::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};
use futures_util::{StreamExt, stream};
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, LINK, LOCATION, RANGE};
use serde_json::Value;
use tokio::time::Instant;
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
    /// Which of its formats, when it has several: one of `FORMATS`. Without it the first of them that is there.
    pub format: Option<String>,
    /// Hand over the code it brings, too. It runs where the model is loaded.
    pub code: bool,
}

impl HfModel {
    pub fn new(name: impl Into<String>, commit: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            commit: commit.into(),
            format: None,
            code: false,
        }
    }
}

/// Formats by the ends of their weights' names, those that run no code when they are loaded first.
pub const FORMATS: [(&str, &[&str]); 5] = [
    ("safetensors", &[".safetensors"]),
    ("gguf", &[".gguf"]),
    ("onnx", &[".onnx", ".onnx_data", ".onnx.data"]),
    ("paddle", &[".pdiparams", ".pdmodel"]),
    ("torch", &[".bin", ".pt", ".pth"]),
];
/// Pickles of a training and weights of others that are called like torch's.
const NO_WEIGHTS: [&str; 8] = [
    "training_args",
    "optimizer",
    "scheduler",
    "scaler",
    "rng_state",
    "random_states",
    "openvino_",
    "sampler",
];
/// What comes along with any format: settings, words and texts. None is a program; what a loader does with them is told in the docs.
const BESIDE: [&str; 9] = [
    ".json",
    ".txt",
    ".md",
    ".yaml",
    ".yml",
    ".model",
    ".jinja",
    ".tiktoken",
    ".vocab",
];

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
    known: Mutex<HashMap<HfModel, Arc<Known>>>,
    /// The Hub asked for fewer questions: none before then.
    quiet_until: Mutex<Option<Instant>>,
}

struct Known {
    v: ModelVersion,
    files: Vec<ModelFile>,
    /// Git's own sum of a small file, by its path.
    git: HashMap<String, String>,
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

fn is_weight_of(format: &str, path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ends = |e: &[&str]| e.iter().any(|e| name.ends_with(e));
    FORMATS.iter().any(|(f, e)| *f == format && ends(e))
        && (format != "torch" || !NO_WEIGHTS.iter().any(|n| name.starts_with(n)))
}

/// What the weights are: what the settings say, else the best of them that is there.
fn format_of(m: &HfModel, files: &[ModelFile]) -> Option<&'static str> {
    let all = FORMATS.iter().map(|(f, _)| *f);
    let mut asked = all.filter(|f| m.format.as_ref().is_none_or(|w| w == f));
    asked.find(|f| files.iter().any(|x| is_weight_of(f, &x.path)))
}

fn is_code(path: &str) -> bool {
    path.ends_with(".py")
}

/// Whether a file is handed over: the weights of that format and what describes them. Code only when the settings allow it.
fn comes_along(m: &HfModel, format: &str, path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let text = ["LICENSE", "LICENCE", "NOTICE"];
    is_weight_of(format, path)
        || BESIDE.iter().any(|e| name.ends_with(e))
        || text.contains(&name)
        || m.code && is_code(path)
}

const ASKS: &str = "its authors ask that their terms are accepted first, on the Hub, by the account whose token the settings name";

fn says_gated(h: &HeaderMap) -> bool {
    h.get("x-error-code").is_some_and(|v| v == "GatedRepo")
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

/// Ends in an error when what came is not what git's sum says. It is no protection against somebody who means it, only against a
/// Hub or a cache that gives another file.
fn as_git_has_it(s: ByteStream, f: &ModelFile, oid: String) -> ByteStream {
    let mut sum = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    sum.update(format!("blob {}\0", f.size).as_bytes());
    let path = f.path.clone();
    let checked = stream::unfold((s, Some(sum)), move |(mut s, mut sum)| {
        let (path, oid) = (path.clone(), oid.clone());
        async move {
            match s.next().await {
                Some(Ok(b)) => {
                    sum.as_mut()?.update(&b);
                    Some((Ok(b), (s, sum)))
                }
                Some(Err(e)) => Some((Err(e), (s, None))),
                None => {
                    let is = sum.take()?.finish();
                    let is: String = is.as_ref().iter().map(|b| format!("{b:02x}")).collect();
                    let wrong = format!("{path}: not the file of that commit");
                    (is != oid).then(|| (Err(SourceError::Other(wrong)), (s, None)))
                }
            }
        }
    });
    Box::pin(checked)
}

impl HuggingFace {
    pub fn new(cfg: HfCfg) -> R<Self> {
        let no = |w: String| Err(SourceError::Settings(w));
        if cfg.url.scheme() != "https" && !cfg.plain_http {
            return no("the address is https".into());
        }
        let mut seen = HashSet::new();
        for m in &cfg.models {
            let HfModel { name, commit, .. } = m;
            if !is_name(name) {
                return no(format!("{name}: a model is `organisation/name`"));
            }
            if !is_commit(commit) {
                return no(format!(
                    "{name}: a commit is its 40 digits; a branch or a tag can move"
                ));
            }
            if let Some(f) = m
                .format
                .as_ref()
                .filter(|f| !FORMATS.iter().any(|(k, _)| k == f))
            {
                return no(format!("{name}: {f} is no format we know"));
            }
            if !seen.insert((name, commit)) {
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
        Ok(Self {
            http,
            cfg,
            known: Mutex::default(),
            quiet_until: Mutex::default(),
        })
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

    /// An error while the Hub wants quiet.
    fn may_ask(&self) -> R<()> {
        let until = *self
            .quiet_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match until.map(|u| u.saturating_duration_since(Instant::now())) {
            Some(d) if !d.is_zero() => other(format!(
                "the Hub has had too many questions from here and wants none for {} s",
                d.as_secs() + 1
            )),
            _ => Ok(()),
        }
    }

    fn too_many(&self, h: &HeaderMap) -> SourceError {
        // `Retry-After: 30`, or its own `RateLimit: "api";r=0;t=30`
        let text = |n: &str| h.get(n).and_then(|v| v.to_str().ok());
        let own = |v: &str| {
            v.split(';')
                .find_map(|p| p.trim().strip_prefix("t=")?.parse().ok())
        };
        let secs = text("retry-after").and_then(|v| v.trim().parse().ok());
        let secs = secs
            .or_else(|| text("ratelimit").and_then(own))
            .unwrap_or(60);
        let until = Instant::now() + Duration::from_secs(secs.clamp(1, 3600));
        *self
            .quiet_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(until);
        self.may_ask().err().unwrap_or(SourceError::Silent)
    }

    async fn json(&self, url: Url) -> R<(HeaderMap, Value)> {
        self.may_ask()?;
        let r = self
            .get(url.clone())
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        let r = r.map_err(|e| SourceError::Other(http::text(e)))?;
        match r.status() {
            s if s.is_success() => {}
            StatusCode::TOO_MANY_REQUESTS => return Err(self.too_many(r.headers())),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN if says_gated(r.headers()) => {
                return Err(SourceError::Unsure(ASKS.into()));
            }
            // a wrong or expired token, or else every model would look gone
            StatusCode::UNAUTHORIZED if self.cfg.token.is_some() => {
                return Err(SourceError::Refused);
            }
            s if s.is_redirection() => {
                let to = r.headers().get(LOCATION).and_then(|v| v.to_str().ok());
                let to = to.and_then(|t| url.join(t).ok());
                let name = to.as_ref().and_then(|t| {
                    let (a, b) = t.path().strip_prefix("/api/models/")?.split_once('/')?;
                    Some(format!("{a}/{}", b.split('/').next()?))
                });
                return Err(SourceError::Unsure(match name.filter(|n| is_name(n)) {
                    Some(n) => format!("it is called {n} now: give it that name in the settings"),
                    None => "the Hub sends us on for it".into(),
                }));
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(SourceError::Unsure(
                    "not there, or not open to this account".into(),
                ));
            }
            StatusCode::NOT_FOUND => {
                // the Hub says what is missing; a bare 404 can come from something in front of it
                let own = r.headers().get("x-error-code");
                let own = own.is_some_and(|c| c == "RepoNotFound" || c == "RevisionNotFound");
                return Err(match own {
                    true => SourceError::NotThere("this commit".into()),
                    false => SourceError::Unsure("the answer is 404, and not the Hub's own".into()),
                });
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

    async fn tree(&self, m: &HfModel) -> R<(Vec<ModelFile>, HashMap<String, String>)> {
        let mut url = self.at(&["api/models", &m.name, "tree", &m.commit]);
        url.set_query(Some("recursive=true"));
        let (mut files, mut git) = (Vec::new(), HashMap::new());
        for _ in 0..MAX_PAGES {
            let (head, v) = self.json(url.clone()).await?;
            let odd = || SourceError::Unsure("the Hub lists something that is no file".into());
            for e in v.as_array().ok_or_else(odd)? {
                match e["type"].as_str().ok_or_else(odd)? {
                    "directory" => continue,
                    "file" => {}
                    _ => return Err(odd()),
                }
                let path = e["path"].as_str().ok_or_else(odd)?;
                check_model_path(path)?;
                if let (true, Some(oid)) = (e["lfs"].is_null(), e["oid"].as_str()) {
                    git.insert(path.into(), oid.into());
                }
                files.push(ModelFile {
                    path: path.into(),
                    size: e["size"].as_u64().ok_or_else(odd)?,
                    // a small file has only git's own sum, which is another
                    sha256: e["lfs"]["oid"].as_str().map(str::to_owned),
                });
                if files.len() > MAX_FILES {
                    return Err(SourceError::Unsure(format!(
                        "it has more than {MAX_FILES} files"
                    )));
                }
            }
            let next = head.get(LINK).and_then(|v| v.to_str().ok());
            let next = next.and_then(|l| l.split_once('<')?.1.split('>').next());
            let Some(next) = next.and_then(|n| url.join(n).ok()) else {
                return match files.is_empty() {
                    true => Err(SourceError::Unusable("it has no files".into())),
                    false => Ok((files, git)),
                };
            };
            if next.origin() != self.cfg.url.origin() {
                return Err(SourceError::Unsure(
                    "its next page is on another host".into(),
                ));
            }
            url = next;
        }
        Err(SourceError::Unsure(format!(
            "its files fill more than {MAX_PAGES} pages"
        )))
    }

    async fn look(&self, m: &HfModel) -> R<Arc<Known>> {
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
            return Err(SourceError::Unsure(
                "the Hub answers for another commit".into(),
            ));
        }
        let (all, git) = self.tree(m).await?;
        let format = format_of(m, &all);
        // `auto_map` names the code, which may even lie in another repository
        let brings = all.iter().any(|f| is_code(&f.path)) || !card["config"]["auto_map"].is_null();
        let own_code = match brings {
            false => OwnCode::None,
            true if m.code && all.iter().any(|f| is_code(&f.path)) => OwnCode::HandedOver,
            true => OwnCode::LeftOut,
        };
        let comes = |f: &ModelFile| format.is_some_and(|x| comes_along(m, x, &f.path));
        let files: Vec<ModelFile> = all.into_iter().filter(comes).collect();
        let fact = |v: Option<String>| v.and_then(|v| Fact::new(&v, Said::Card));
        let facts = ModelFacts {
            task: fact(texts(&card["pipeline_tag"])),
            format: format.and_then(|f| Fact::new(f, Said::Files)),
            architecture: fact(
                card["config"]["architectures"][0]
                    .as_str()
                    .map(str::to_owned),
            ),
            licence: fact(licence_of(&card)),
            size_bytes: format.map(|_| files.iter().map(|f| f.size).fold(0, u64::saturating_add)),
            pickle: format.map(|f| f == "torch"),
            own_code: Some(own_code),
            // `false`, or `"auto"` and `"manual"` for how they give it
            gated: Some(!matches!(card["gated"], Value::Null | Value::Bool(false))),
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
            whole: true,
        };
        let new = Arc::new(Known { v, files, git });
        let mut k = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        k.insert(m.clone(), new.clone());
        Ok(new)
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
        self.may_ask()?;
        for _ in 0..MAX_REDIRECTS {
            let r = self.get(url.clone());
            let r = match from {
                0 => r,
                n => r.header(RANGE, format!("bytes={n}-")),
            };
            let r = r.send().await;
            let r = r.map_err(|e| SourceError::Other(http::text(e)))?;
            if r.status() == StatusCode::TOO_MANY_REQUESTS {
                return Err(self.too_many(r.headers()));
            }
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
                Ok(k) => models.push(k.v.clone()),
                // it is the account and not the model
                Err(SourceError::Refused) => return Err(SourceError::Refused),
                Err(e) => {
                    problems.push(Problem {
                        what: m.name.clone(),
                        why: e.to_string(),
                        kind: e.kind(),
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
        self.in_time(async { Ok(self.look(m).await?.v.clone()) })
            .await
    }

    async fn files(&self, m: &ModelVersion) -> R<Vec<ModelFile>> {
        let m = self.named(&m.name, &m.version)?;
        let k = self.in_time(self.look(m)).await?;
        match k.v.facts.format {
            Some(_) => Ok(k.files.clone()),
            None => Err(SourceError::Unusable(format!(
                "{}: no weights in {}",
                m.name,
                m.format.as_deref().unwrap_or("a format we know")
            ))),
        }
    }

    async fn read(&self, m: &ModelVersion, f: &ModelFile, from: u64) -> R<ByteStream> {
        let m = self.named(&m.name, &m.version)?;
        check_model_path(&f.path)?;
        let k = self.in_time(self.look(m)).await?;
        if !k.files.iter().any(|x| x.path == f.path) {
            return Err(SourceError::NotThere(format!("{} {}", m.name, f.path)));
        }
        if from > 0 && from == f.size {
            // no server gives a part that is empty
            return Ok(Box::pin(stream::empty()));
        }
        let url = self.at(&[&m.name, "resolve", &m.commit, &f.path]);
        let r = self.in_time(self.fetch(url, from)).await?;
        match r.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => match says_gated(r.headers()) {
                true => Err(SourceError::Unusable(format!("{}: {ASKS}", m.name))),
                false => Err(SourceError::Refused),
            },
            StatusCode::NOT_FOUND => Err(SourceError::NotThere(format!("{} {}", m.name, f.path))),
            s if !s.is_success() => other(format!("the Hub answers {}", s.as_u16())),
            _ => {
                let s = rest_of(r, f, from)?;
                // a small file has no sha256 there, but git's own sum, of all of it
                let git = k.git.get(&f.path).filter(|_| from == 0);
                Ok(match git {
                    Some(oid) => as_git_has_it(s, f, oid.clone()),
                    None => s,
                })
            }
        }
    }
}
