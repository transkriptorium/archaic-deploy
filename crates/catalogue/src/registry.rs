//! The images of an OCI registry and what they say about themselves. It asks with GET and HEAD only, which an account
//! that may pull is allowed, and only for the repositories its settings name.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use archaic_deploy_core::{Described, clean, describe_labels};
use futures_util::{StreamExt, TryStreamExt, future::join_all, stream};
use reqwest::header::{ACCEPT, HeaderMap, LINK, WWW_AUTHENTICATE};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{Account, Kind, Problem, http};

/// Requests in flight at once.
const AT_ONCE: usize = 8;
/// The most pages of tags, and tags, that a repository may have.
const MAX_PAGES: usize = 100;
const MAX_LISTED: usize = 20_000;
const MANIFESTS: &str = "application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json";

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
    /// The most tags read of one repository: `latest`, then versions, the highest first, then the others by name. A
    /// registry does not say how old a tag is.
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
    /// It answers, and nothing of it could be used: no list is better than an empty one.
    #[error("nothing in the registry could be read, {} problems", .0.len())]
    Nothing(Vec<Problem>),
}

/// One image: a digest, under every tag that names it now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub repository: String,
    pub tags: Vec<String>,
    /// Of what the tag names, also when that is an index of several machines' images: what a deployment is pinned by.
    pub digest: String,
    /// Of the one image the description was read from: the tag's own, or the index's for `platform`.
    pub image_digest: String,
    /// `linux/amd64`, with its variant if the index names one.
    pub platform: String,
    /// As the image says it, RFC 3339.
    pub created: Option<String>,
    /// To be fetched, compressed.
    pub size_bytes: u64,
    pub described: Described,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    /// By repository, then newest first.
    pub images: Vec<Image>,
    pub problems: Vec<Problem>,
}

/// Of one that is `Partly` read something is missing, and not everything that is missing stands in `problems`. What an earlier
/// reading had is over only when a problem of its name is `Kind::Gone`, or when `Registry::have` says so.
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub enum Reading {
    Whole(Listing),
    Partly(Listing),
}

/// What `Registry::have` finds for one tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Has {
    /// It names this digest now.
    There(String),
    /// The registry says that it is not there.
    Gone,
    /// It gives no clear answer, or was not asked.
    Unknown,
}

#[derive(Clone)]
struct Known {
    created: Option<String>,
    size_bytes: u64,
    described: Described,
    image_digest: String,
    platform: String,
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
    /// The registry says so in its own words. A bare 404 can come from something in front of it.
    NotThere,
    /// No answer, or not all of it.
    Gone(String),
    /// It would have the account sent to a host the settings do not trust.
    Realm,
    /// It keeps its content on another host.
    Elsewhere,
    /// An answer that cannot be used. The next one may be better.
    Wrong(String),
    /// It was read whole, and is nothing for us.
    Unfit(String),
}

impl No {
    /// The registry would answer nothing more to any question.
    fn whole(&self) -> bool {
        matches!(self, No::Realm | No::Status(StatusCode::TOO_MANY_REQUESTS))
    }

    /// It need not be the image that is wrong: when nothing at all can be read, it is the registry or the account.
    fn trouble(&self) -> bool {
        self.whole()
            || self.refused()
            || matches!(self, No::Gone(_))
            || matches!(self, No::Status(s) if s.is_server_error())
    }

    fn kind(&self) -> Kind {
        match self {
            No::Unfit(_) | No::NotThere => Kind::Gone,
            _ => Kind::Unread,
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
            No::NotThere => "not there".into(),
            No::Status(s) => format!("the registry answers {}", s.as_u16()),
            No::Realm => {
                "it wants its account sent to another host, which the settings do not trust".into()
            }
            No::Elsewhere => {
                "it keeps its content on another host, which is not followed: no image says what it is".into()
            }
            No::Gone(w) | No::Wrong(w) | No::Unfit(w) => clean(w, 200),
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

/// Whether the registry itself says that there is no such thing, and not a page of something in front of it.
fn unknown(body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Says {
        errors: Vec<One>,
    }
    #[derive(Deserialize)]
    struct One {
        code: String,
    }
    let own = |e: &One| matches!(e.code.as_str(), "MANIFEST_UNKNOWN" | "NAME_UNKNOWN");
    serde_json::from_slice::<Says>(body).is_ok_and(|s| s.errors.iter().any(own))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The official form: parts of lower case letters and digits, between them `.`, `_`, `__` or dashes.
fn is_repository(r: &str) -> bool {
    let own = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let between = |s: &str| matches!(s, "" | "." | "_" | "__") || s.bytes().all(|b| b == b'-');
    r.len() <= 255
        && r.split('/')
            .all(|p| p.starts_with(own) && p.ends_with(own) && p.split(own).all(between))
}

/// The official form. A tag becomes part of an address, so nothing else is ever asked for.
fn is_tag(t: &str) -> bool {
    (1..=128).contains(&t.len())
        && !t.starts_with(['.', '-'])
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// What signing tools put beside an image, `sha256-<digest>` with or without `.sig` and the like: no image.
fn is_signature(t: &str) -> bool {
    let hex = t.strip_prefix("sha256-").and_then(|h| h.get(..64));
    hex.is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `v0.11.0-rc1` as its numbers and whether it is a release; `None` for a tag that is no version.
fn version(tag: &str) -> Option<(Vec<u64>, bool)> {
    let t = tag.strip_prefix('v').unwrap_or(tag);
    let (numbers, rest) = t.split_at(t.find(['-', '_']).unwrap_or(t.len()));
    let numbers: Result<Vec<u64>, _> = numbers.split('.').map(str::parse).collect();
    Some((numbers.ok()?, rest.is_empty()))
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

fn gone(e: reqwest::Error) -> No {
    No::Gone(e.without_url().to_string())
}

impl From<http::Cut> for No {
    fn from(c: http::Cut) -> Self {
        match c {
            http::Cut::TooBig => No::Wrong("too big to be read".into()),
            http::Cut::Gone(w) => No::Gone(w),
        }
    }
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
        // shortcut: no redirect is followed, so of a registry that keeps its blobs elsewhere (S3) nothing is described;
        // add a list of hosts for it when one of ours does
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(10))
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
    pub async fn read(&self) -> Result<Reading, RegistryError> {
        tokio::time::timeout(self.cfg.timeout, self.read_all())
            .await
            .unwrap_or(Err(RegistryError::Silent))
    }

    /// Whether these tags, each with its repository, are there now: for those that an earlier reading had and the last one does
    /// not mention. One answer for each, in their order. All of it takes at most the time of one reading, and it ends when the
    /// registry wants fewer questions, or when eight in a row have no clear answer: then it is the registry and not the tag.
    pub async fn have(&self, tags: &[(String, String)]) -> Vec<Has> {
        let mut all = vec![Has::Unknown; tags.len()];
        let named =
            |(repo, tag): &(String, String)| self.cfg.repositories.contains(repo) && is_tag(tag);
        let asks: Vec<usize> = (0..tags.len()).filter(|&i| named(&tags[i])).collect();
        let ask = async {
            for some in asks.chunks(AT_ONCE) {
                let ones = some.iter().map(|&i| self.has(&tags[i].0, &tags[i].1));
                let found = join_all(ones).await;
                let quiet = |f: &Result<Has, No>| {
                    matches!(f, Err(No::Status(StatusCode::TOO_MANY_REQUESTS)))
                };
                let end = found.iter().any(quiet) || found.iter().all(Result::is_err);
                for (&i, f) in some.iter().zip(found) {
                    all[i] = f.unwrap_or(Has::Unknown);
                }
                if end {
                    break;
                }
            }
        };
        // what had no answer in time has none
        let _ = tokio::time::timeout(self.cfg.timeout, ask).await;
        all
    }

    /// An error is no clear answer.
    async fn has(&self, repo: &str, tag: &str) -> Result<Has, No> {
        match self.manifest(repo, tag).await {
            Ok((head, _)) => {
                let d = head.get("docker-content-digest");
                let d = d.and_then(|v| v.to_str().ok()).filter(|d| is_digest(d));
                d.map(|d| Has::There(d.to_owned()))
                    .ok_or_else(|| No::Wrong("no digest".into()))
            }
            Err(No::NotThere) => Ok(Has::Gone),
            Err(e) => Err(e),
        }
    }

    /// What a tag names. A HEAD has no words for why there is nothing, so then it is asked once more.
    async fn manifest(&self, repo: &str, tag: &str) -> Result<(HeaderMap, Vec<u8>), No> {
        let url = self.at(repo, &format!("manifests/{tag}"))?;
        match self.ask(Method::HEAD, repo, url.clone()).await {
            Err(No::Status(StatusCode::NOT_FOUND)) => self.ask(Method::GET, repo, url).await,
            r => r,
        }
    }

    /// How many digests are known.
    pub fn remembered(&self) -> usize {
        lock(&self.known).len()
    }

    /// One answer, at most `MAX_ANSWER` of it. The account or a token goes with it once the registry asks for one.
    async fn ask(&self, m: Method, repo: &str, url: Url) -> Result<(HeaderMap, Vec<u8>), No> {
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
            let r = r.send().await.map_err(gone)?;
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
            return match r.status() {
                StatusCode::NOT_FOUND => {
                    let b = http::body(r).await?;
                    Err(match unknown(&b) {
                        true => No::NotThere,
                        false => No::Status(StatusCode::NOT_FOUND),
                    })
                }
                s if s.is_redirection() => Err(No::Elsewhere),
                s if !s.is_success() => Err(No::Status(s)),
                _ => Ok((r.headers().clone(), http::body(r).await?)),
            };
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
        let r = r.send().await.map_err(gone)?;
        if !r.status().is_success() {
            return Err(No::Status(r.status()));
        }
        // no image is wrong when this is: without a token nothing can be read
        let t = http::body(r).await.map_err(No::from);
        let t = t.and_then(|b| json::<Token>(&b));
        let t = t.map_err(|e| No::Gone(e.why()))?;
        let t = t.token.or(t.access_token);
        t.ok_or_else(|| No::Gone("the registry's token answer holds none".into()))
    }

    fn at(&self, repo: &str, rest: &str) -> Result<Url, No> {
        let url = self.base.join(&format!("{repo}/{rest}"));
        url.map_err(|e| No::Wrong(e.to_string()))
    }

    /// The tags in the order they are read, and how many entries are no tags.
    async fn tags(&self, repo: &str) -> Result<(Vec<String>, usize), No> {
        #[derive(Deserialize)]
        struct Tags {
            tags: Option<Vec<String>>,
        }
        let (mut all, mut listed) = (Vec::new(), 0);
        let mut url = self.at(repo, "tags/list?n=1000")?;
        for _ in 0..MAX_PAGES {
            let (head, body) = self.ask(Method::GET, repo, url.clone()).await?;
            let tags = json::<Tags>(&body)?.tags.unwrap_or_default();
            listed += tags.len();
            if listed > MAX_LISTED {
                return Err(No::Wrong(format!("more than {MAX_LISTED} tags")));
            }
            all.extend(tags.into_iter().filter(|t| is_tag(t)));
            let next = head.get(LINK).and_then(|v| v.to_str().ok());
            let next = next.and_then(|l| l.split_once('<')?.1.split('>').next());
            let Some(next) = next.and_then(|n| url.join(n).ok()) else {
                let odd = listed - all.len();
                all.retain(|t| !is_signature(t));
                // `latest` first: it is what most deployments of an image without versions follow
                all.sort_by_cached_key(|t| {
                    (t != "latest", std::cmp::Reverse(version(t)), t.clone())
                });
                all.dedup();
                return Ok((all, odd));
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
        // it is the content that is not there, and not the tag
        let r = self.ask(Method::GET, repo, url).await.map_err(|e| match e {
            No::NotThere => No::Wrong("its content is not there".into()),
            e => e,
        });
        let (_, body) = r?;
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
            manifests: Option<Vec<Part>>,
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
            variant: Option<String>,
        }
        #[derive(Deserialize)]
        struct Config {
            #[serde(flatten)]
            platform: Platform,
            created: Option<String>,
            config: Option<Inner>,
        }
        #[derive(Default, Deserialize)]
        struct Inner {
            #[serde(rename = "Labels")]
            labels: Option<BTreeMap<String, String>>,
        }

        let (head, _) = self.manifest(repo, tag).await?;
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
        const NONE: &str = "no image for linux/amd64";
        const MIXED: &str = "its manifest is an image and an index at once, or neither";
        let ours = |p: &Platform| p.os == "linux" && p.architecture == "amd64";
        let mut image_digest = digest.clone();
        let mut variant = None;
        if let Some(entries) = m.manifests.take() {
            if m.config.is_some() {
                return Err(No::Unfit(MIXED.into()));
            }
            // what a build adds about itself stands there too, for the platform `unknown`
            let of = |p: &Part| {
                p.platform
                    .as_ref()
                    .filter(|p| ours(p))
                    .map(|p| p.variant.clone())
            };
            let mut fit: Vec<_> = entries.iter().filter_map(|p| Some((of(p)?, p))).collect();
            fit.sort_by(|a, b| a.0.cmp(&b.0));
            let (v, p) = match &fit[..] {
                [] => return Err(No::Unfit(NONE.into())),
                [a, b, ..] if a.0 == b.0 => {
                    return Err(No::Unfit("two images for the same linux/amd64".into()));
                }
                [(v, p), ..] => (v, p),
            };
            (image_digest, variant) = (p.digest.clone(), v.clone());
            m = json(&self.content(repo, "manifests", &image_digest).await?)?;
        }
        let (Some(config), None) = (m.config, &m.manifests) else {
            return Err(No::Unfit(MIXED.into()));
        };
        let c: Config = json(&self.content(repo, "blobs", &config.digest).await?)?;
        // an index can say another platform than the image itself
        if !ours(&c.platform) {
            return Err(No::Unfit(NONE.into()));
        }
        let parts = m.layers.iter().chain([&config]);
        let k = Known {
            created: c.created.map(|c| clean(&c, 40)),
            size_bytes: parts.fold(0, |n, p| n.saturating_add(p.size)),
            platform: variant.map_or("linux/amd64".into(), |v| {
                format!("linux/amd64/{}", clean(&v, 20))
            }),
            image_digest,
            described: describe_labels(&c.config.unwrap_or_default().labels.unwrap_or_default()),
        };
        lock(&self.known).insert(digest.clone(), k.clone());
        Ok((digest, k))
    }

    async fn read_all(&self) -> Result<Reading, RegistryError> {
        let mut problems = Vec::new();
        let mut asks = Vec::new();
        let mut trouble = None;
        let mut failed = false;
        let mut elsewhere = false;
        let max = self.cfg.max_tags;
        for repo in &self.cfg.repositories {
            let mut say = |why, kind| {
                let what = repo.clone();
                problems.push(Problem { what, why, kind });
            };
            let (tags, odd) = match self.tags(repo).await {
                Ok(t) => t,
                Err(e) if e.whole() => return Err(e.into()),
                Err(e) => {
                    say(e.why(), e.kind());
                    failed = true;
                    if e.trouble() {
                        trouble.get_or_insert(e);
                    }
                    continue;
                }
            };
            if odd > 0 {
                say(format!("{odd} names in its list are no tags"), Kind::Note);
            }
            if tags.len() > max {
                let left = tags.len() - max;
                say(
                    format!("{left} of {} tags are not read", tags.len()),
                    Kind::Note,
                );
                failed = true;
            }
            asks.extend(tags.into_iter().take(max).map(|t| (repo.clone(), t)));
        }
        let read: Vec<_> = stream::iter(asks)
            .map(|(repo, tag)| async move {
                match self.one(&repo, &tag).await {
                    Err(e) if e.whole() => Err(RegistryError::from(e)),
                    r => Ok((repo, tag, r)),
                }
            })
            .buffered(AT_ONCE)
            .try_collect()
            .await?;
        let mut images: BTreeMap<(String, String), Image> = BTreeMap::new();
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
                        image_digest: k.image_digest,
                        platform: k.platform,
                    };
                    let i = images
                        .entry((repo.clone(), digest.clone()))
                        .or_insert_with(new);
                    i.tags.push(tag);
                }
                Err(No::Elsewhere) if std::mem::replace(&mut elsewhere, true) => {}
                Err(e) => {
                    let what = match e {
                        No::Elsewhere => self.cfg.host.clone(),
                        _ => format!("{repo}:{tag}"),
                    };
                    problems.push(Problem {
                        what,
                        why: e.why(),
                        kind: e.kind(),
                    });
                    failed = true;
                    if e.trouble() {
                        trouble.get_or_insert(e);
                    }
                }
            }
        }
        if let (true, Some(e)) = (images.is_empty(), trouble) {
            return Err(e.into());
        }
        if images.is_empty() && failed {
            problems.sort_by(|a, b| a.what.cmp(&b.what));
            return Err(RegistryError::Nothing(problems));
        }
        let mut images: Vec<_> = images.into_values().collect();
        for i in &mut images {
            i.tags
                .sort_by_cached_key(|t| (std::cmp::Reverse(version(t)), t.clone()));
        }
        images.sort_by(|a, b| {
            (&a.repository, &b.created, &a.tags).cmp(&(&b.repository, &a.created, &b.tags))
        });
        problems.sort_by(|a, b| a.what.cmp(&b.what));
        // what no tag read now names; one that failed just now is read again next time
        let seen: HashSet<&str> = images.iter().map(|i| i.digest.as_str()).collect();
        lock(&self.known).retain(|d, _| seen.contains(d.as_str()));
        let l = Listing { images, problems };
        Ok(match failed {
            true => Reading::Partly(l),
            false => Reading::Whole(l),
        })
    }
}
