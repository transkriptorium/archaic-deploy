//! The images of an OCI registry and what they say about themselves. It asks with GET and HEAD only, which an account
//! that may pull is allowed, and only for the repositories its settings name.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use archaic_deploy_core::{Described, clean, describe_labels};
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::header::{ACCEPT, HeaderMap, LINK, WWW_AUTHENTICATE};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

/// Requests in flight at once.
const AT_ONCE: usize = 8;
/// The most that is read of one answer: manifests and configs are some KiB.
const MAX_ANSWER: usize = 4 << 20;
/// The most pages of tags read of one repository, at up to 1000 a page.
const MAX_PAGES: usize = 100;
const MANIFESTS: &str = "application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json";

/// A user and a password, never shown.
#[derive(Clone)]
pub struct Account {
    user: String,
    password: String,
}

impl Account {
    pub fn new(user: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            password: password.into(),
        }
    }
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Account(..)")
    }
}

#[derive(Debug, Clone)]
pub struct RegistryCfg {
    /// `registry.example` or `registry.example:5000`.
    pub host: String,
    /// Only for tests and a registry on the same machine.
    pub plain_http: bool,
    pub account: Option<Account>,
    /// What is read, as in `archaic/lines`.
    pub repositories: Vec<String>,
    /// Besides the registry itself, who may be sent its account for a token. https only.
    pub token_origins: Vec<Url>,
    /// The most tags read of one repository.
    pub max_tags: usize,
    /// How long one whole reading may take.
    pub timeout: Duration,
}

impl Default for RegistryCfg {
    fn default() -> Self {
        Self {
            host: String::new(),
            plain_http: false,
            account: None,
            repositories: vec![],
            token_origins: vec![],
            max_tags: 500,
            timeout: Duration::from_secs(120),
        }
    }
}

/// Of the whole registry. No text of it holds an account.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("the registry's settings: {0}")]
    Settings(String),
    #[error("the registry refuses the account")]
    Refused,
    #[error("the registry did not answer in time")]
    Silent,
    #[error("the registry cannot be read: {0}")]
    Other(String),
}

/// One image: a digest, under every tag that names it now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub repository: String,
    pub tags: Vec<String>,
    /// Of what the tag names, also when that is an index of several machines' images: what a deployment is pinned by.
    pub digest: String,
    /// As the image says it, RFC 3339.
    pub created: Option<String>,
    /// To be fetched, compressed.
    pub size_bytes: u64,
    pub described: Described,
}

/// Something of the registry that could not be read; the rest of the reading stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Problem {
    /// A repository or `repository:tag`.
    pub what: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    /// By repository, then newest first.
    pub images: Vec<Image>,
    pub problems: Vec<Problem>,
}

#[derive(Clone)]
struct Known {
    created: Option<String>,
    size_bytes: u64,
    described: Described,
}

#[derive(Clone)]
enum Way {
    Password,
    Token(String),
}

/// Why one question was not answered.
#[derive(Debug)]
enum No {
    Status(StatusCode),
    /// No answer, or not all of it.
    Gone(String),
    /// It would have the account sent to a host the settings do not trust.
    Realm,
    /// An answer that cannot be used.
    Wrong(String),
}

impl No {
    /// It is the registry that fails, not one image of it: a list without the rest would pass for the whole one.
    fn whole(&self) -> bool {
        match self {
            No::Status(s) => s.is_server_error() || *s == StatusCode::TOO_MANY_REQUESTS,
            No::Gone(_) | No::Realm => true,
            No::Wrong(_) => false,
        }
    }

    fn refused(&self) -> bool {
        matches!(
            self,
            No::Status(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        )
    }

    fn why(&self) -> String {
        match self {
            no if no.refused() => "the account may not read it".into(),
            No::Status(StatusCode::NOT_FOUND) => "not there".into(),
            No::Status(s) if s.is_redirection() => {
                "the registry sends us to another host for it".into()
            }
            No::Status(s) => format!("the registry answers {}", s.as_u16()),
            No::Realm => {
                "it wants its account sent to another host, which the settings do not trust".into()
            }
            No::Gone(w) | No::Wrong(w) => clean(w, 200),
        }
    }
}

impl From<No> for RegistryError {
    fn from(n: No) -> Self {
        match n.refused() {
            true => Self::Refused,
            false => Self::Other(n.why()),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_repository(r: &str) -> bool {
    r.split('/').all(|p| {
        p.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    })
}

fn is_digest(d: &str) -> bool {
    d.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn digest_of(b: &[u8]) -> String {
    let hex: String = Sha256::digest(b)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{hex}")
}

fn json<T: serde::de::DeserializeOwned>(b: &[u8]) -> Result<T, No> {
    serde_json::from_slice(b).map_err(|e| No::Wrong(format!("not what was expected: {e}")))
}

/// `realm="..."` and the like in a `WWW-Authenticate: Bearer` header.
fn param<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let at = header.find(&format!("{name}=\""))? + name.len() + 2;
    header[at..].split('"').next()
}

pub struct Registry {
    http: reqwest::Client,
    base: Url,
    cfg: RegistryCfg,
    /// By digest, whose content never changes.
    known: Mutex<HashMap<String, Known>>,
    /// How each repository wants to be asked.
    ways: Mutex<HashMap<String, Way>>,
}

impl Registry {
    pub fn new(cfg: RegistryCfg) -> Result<Self, RegistryError> {
        let no = |m: &str| RegistryError::Settings(m.into());
        if cfg.host.is_empty() || cfg.host.contains(['/', '@', '?', '#', '\\', ' ']) {
            return Err(no(
                "`host` is a name with or without a port, as in `registry.example:5000`",
            ));
        }
        let scheme = if cfg.plain_http { "http" } else { "https" };
        let base = Url::parse(&format!("{scheme}://{}/v2/", cfg.host))
            .map_err(|e| no(&format!("`host`: {e}")))?;
        if cfg.repositories.is_empty() || !cfg.repositories.iter().all(|r| is_repository(r)) {
            return Err(no(
                "`repositories` names each one whole, as in `archaic/lines`",
            ));
        }
        if cfg.token_origins.iter().any(|u| u.scheme() != "https") {
            return Err(no("`token_origins` are https addresses"));
        }
        // shortcut: no redirect is followed, so a registry that keeps its blobs elsewhere (S3) shows a problem per image;
        // add a list of hosts for it when one of ours does
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| no(&e.to_string()))?;
        Ok(Self {
            http,
            base,
            cfg,
            known: Mutex::default(),
            ways: Mutex::default(),
        })
    }

    /// Everything the settings name, as it is now. What fails for one image stands in `problems`; an error is of the whole registry.
    pub async fn read(&self) -> Result<Listing, RegistryError> {
        tokio::time::timeout(self.cfg.timeout, self.read_all())
            .await
            .unwrap_or(Err(RegistryError::Silent))
    }

    /// One answer, at most `MAX_ANSWER` of it. The account or a token goes with it once the registry asks for one.
    async fn ask(&self, m: Method, repo: &str, url: Url) -> Result<(HeaderMap, Vec<u8>), No> {
        let gone = |e: reqwest::Error| No::Gone(e.without_url().to_string());
        for again in [true, false] {
            let mut r = self
                .http
                .request(m.clone(), url.clone())
                .header(ACCEPT, MANIFESTS);
            let way = lock(&self.ways).get(repo).cloned();
            r = match (way, &self.cfg.account) {
                (Some(Way::Token(t)), _) => r.bearer_auth(t),
                (Some(Way::Password), Some(a)) => r.basic_auth(&a.user, Some(&a.password)),
                _ => r,
            };
            let mut r = r.send().await.map_err(gone)?;
            if r.status() == StatusCode::UNAUTHORIZED && again {
                let asks = r.headers().get(WWW_AUTHENTICATE);
                let asks = asks.and_then(|v| v.to_str().ok()).unwrap_or_default();
                let way = match asks.split_once(' ') {
                    Some((s, _)) if s.eq_ignore_ascii_case("basic") => Way::Password,
                    Some((s, p)) if s.eq_ignore_ascii_case("bearer") => {
                        Way::Token(self.token(repo, p).await?)
                    }
                    _ => return Err(No::Status(r.status())),
                };
                lock(&self.ways).insert(repo.into(), way);
                continue;
            }
            if !r.status().is_success() {
                return Err(No::Status(r.status()));
            }
            let mut body = Vec::new();
            while let Some(c) = r.chunk().await.map_err(gone)? {
                if body.len() + c.len() > MAX_ANSWER {
                    return Err(No::Wrong("too big to be read".into()));
                }
                body.extend_from_slice(&c);
            }
            return Ok((r.headers().clone(), body));
        }
        unreachable!("the second round always returns")
    }

    async fn token(&self, repo: &str, asks: &str) -> Result<String, No> {
        #[derive(Deserialize)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        let realm = param(asks, "realm").and_then(|r| Url::parse(r).ok());
        // the account goes there
        let mut realm = realm
            .filter(|r| {
                let trusted = self.cfg.token_origins.iter().chain([&self.base]);
                trusted.into_iter().any(|t| t.origin() == r.origin())
            })
            .ok_or(No::Realm)?;
        realm
            .query_pairs_mut()
            .extend_pairs(param(asks, "service").map(|s| ("service", s)))
            .append_pair("scope", &format!("repository:{repo}:pull"));
        let mut r = self.http.get(realm);
        if let Some(a) = &self.cfg.account {
            r = r.basic_auth(&a.user, Some(&a.password));
        }
        let gone = |e: reqwest::Error| No::Gone(e.without_url().to_string());
        let r = r.send().await.map_err(gone)?;
        if !r.status().is_success() {
            return Err(No::Status(r.status()));
        }
        let t: Token = r.json().await.map_err(gone)?;
        let t = t.token.or(t.access_token);
        t.ok_or_else(|| No::Gone("the registry's token answer holds none".into()))
    }

    fn at(&self, repo: &str, rest: &str) -> Result<Url, No> {
        let url = self.base.join(&format!("{repo}/{rest}"));
        url.map_err(|e| No::Wrong(e.to_string()))
    }

    async fn tags(&self, repo: &str) -> Result<Vec<String>, No> {
        #[derive(Deserialize)]
        struct Tags {
            tags: Option<Vec<String>>,
        }
        let mut all = Vec::new();
        let mut url = self.at(repo, "tags/list?n=1000")?;
        for _ in 0..MAX_PAGES {
            let (head, body) = self.ask(Method::GET, repo, url.clone()).await?;
            all.extend(json::<Tags>(&body)?.tags.unwrap_or_default());
            let next = head.get(LINK).and_then(|v| v.to_str().ok());
            let next = next.and_then(|l| l.split_once('<')?.1.split('>').next());
            let Some(next) = next.and_then(|n| url.join(n).ok()) else {
                all.sort();
                all.dedup();
                return Ok(all);
            };
            if next.origin() != self.base.origin() {
                return Err(No::Wrong("its next page is on another host".into()));
            }
            url = next;
        }
        Err(No::Wrong(format!("more than {MAX_PAGES} pages of tags")))
    }

    /// What stands under a digest, checked against it.
    async fn content(&self, repo: &str, kind: &str, digest: &str) -> Result<Vec<u8>, No> {
        if !is_digest(digest) {
            return Err(No::Wrong("not a sha256 digest".into()));
        }
        let url = self.at(repo, &format!("{kind}/{digest}"))?;
        let (_, body) = self.ask(Method::GET, repo, url).await?;
        match digest_of(&body) == digest {
            true => Ok(body),
            false => Err(No::Wrong("its content is not what its digest says".into())),
        }
    }

    async fn one(&self, repo: &str, tag: &str) -> Result<(String, Known), No> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Manifest {
            config: Option<Part>,
            #[serde(default)]
            layers: Vec<Part>,
            #[serde(default)]
            manifests: Vec<Part>,
        }
        #[derive(Deserialize)]
        struct Part {
            digest: String,
            size: u64,
            platform: Option<Platform>,
        }
        #[derive(Deserialize)]
        struct Platform {
            os: String,
            architecture: String,
        }
        #[derive(Deserialize)]
        struct Config {
            created: Option<String>,
            config: Option<Inner>,
        }
        #[derive(Default, Deserialize)]
        struct Inner {
            #[serde(rename = "Labels")]
            labels: Option<BTreeMap<String, String>>,
        }

        let url = self.at(repo, &format!("manifests/{tag}"))?;
        let (head, _) = self.ask(Method::HEAD, repo, url).await?;
        let digest = head
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| No::Wrong("the registry does not say its digest".into()))?
            .to_owned();
        if let Some(k) = lock(&self.known).get(&digest).cloned() {
            return Ok((digest, k));
        }
        // by the digest from here on: the tag may move meanwhile
        let mut m: Manifest = json(&self.content(repo, "manifests", &digest).await?)?;
        let ours = |p: &&Part| {
            let p = p.platform.as_ref();
            p.is_some_and(|p| p.os == "linux" && p.architecture == "amd64")
        };
        if let Some(p) = m.manifests.iter().find(ours) {
            m = json(&self.content(repo, "manifests", &p.digest).await?)?;
        }
        let config = m
            .config
            .ok_or_else(|| No::Wrong("no image for linux/amd64".into()))?;
        let c: Config = json(&self.content(repo, "blobs", &config.digest).await?)?;
        let parts = m.layers.iter().chain([&config]);
        let k = Known {
            created: c.created.map(|c| clean(&c, 40)),
            size_bytes: parts.fold(0, |n, p| n.saturating_add(p.size)),
            described: describe_labels(&c.config.unwrap_or_default().labels.unwrap_or_default()),
        };
        lock(&self.known).insert(digest.clone(), k.clone());
        Ok((digest, k))
    }

    async fn read_all(&self) -> Result<Listing, RegistryError> {
        let mut problems = Vec::new();
        let mut asks = Vec::new();
        let mut closed = 0;
        let max = self.cfg.max_tags;
        for repo in &self.cfg.repositories {
            let tags = match self.tags(repo).await {
                Ok(t) => t,
                Err(e) if e.whole() => return Err(e.into()),
                Err(e) => {
                    closed += usize::from(e.refused());
                    let (what, why) = (repo.clone(), e.why());
                    problems.push(Problem { what, why });
                    continue;
                }
            };
            if tags.len() > max {
                problems.push(Problem {
                    what: repo.clone(),
                    why: format!("{} of {} tags are not read", tags.len() - max, tags.len()),
                });
            }
            asks.extend(tags.into_iter().take(max).map(|t| (repo, t)));
        }
        if closed == self.cfg.repositories.len() {
            return Err(RegistryError::Refused);
        }
        let read: Vec<_> = stream::iter(asks)
            .map(|(repo, tag)| async move {
                match self.one(repo, &tag).await {
                    Err(e) if e.whole() => Err(RegistryError::from(e)),
                    r => Ok((repo, tag, r)),
                }
            })
            .buffered(AT_ONCE)
            .try_collect()
            .await?;
        let mut images: BTreeMap<(&String, String), Image> = BTreeMap::new();
        for (repo, tag, r) in read {
            match r {
                Ok((digest, k)) => {
                    let new = || Image {
                        repository: repo.clone(),
                        tags: vec![],
                        digest: digest.clone(),
                        created: k.created,
                        size_bytes: k.size_bytes,
                        described: k.described,
                    };
                    let i = images.entry((repo, digest.clone())).or_insert_with(new);
                    i.tags.push(tag);
                }
                Err(e) => problems.push(Problem {
                    what: format!("{repo}:{tag}"),
                    why: e.why(),
                }),
            }
        }
        let mut images: Vec<_> = images.into_values().collect();
        images.sort_by(|a, b| {
            (&a.repository, &b.created, &a.tags).cmp(&(&b.repository, &a.created, &b.tags))
        });
        problems.sort_by(|a, b| a.what.cmp(&b.what));
        if problems.is_empty() {
            // what no tag names any more
            let seen: HashSet<&str> = images.iter().map(|i| i.digest.as_str()).collect();
            lock(&self.known).retain(|d, _| seen.contains(d.as_str()));
        }
        Ok(Listing { images, problems })
    }
}
