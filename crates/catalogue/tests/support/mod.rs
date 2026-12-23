//! A small registry in this process. It counts what it is asked.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use archaic_deploy_catalogue::{Listing, Reading, Registry, RegistryCfg, RegistryError};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, Response, StatusCode, header};
use base64::Engine;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const LABEL: &str = archaic_deploy_core::LABEL_SERVICE;

pub fn digest(b: &[u8]) -> String {
    let hex: String = Sha256::digest(b)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{hex}")
}

pub fn description(name: &str) -> String {
    json!({"schema": 1, "name": name, "version": "0.2.0", "memory": {"cpu": {"ram_mib": 100}}})
        .to_string()
}

pub fn registry(c: RegistryCfg) -> Registry {
    Registry::new(c).unwrap()
}

/// What was read, whole or not, for tests of what is in it.
pub trait All {
    fn all(&self) -> impl Future<Output = Result<Listing, RegistryError>>;
}

impl All for Registry {
    async fn all(&self) -> Result<Listing, RegistryError> {
        match self.read().await {
            Ok(Reading::Whole(l) | Reading::Partly(l)) => Ok(l),
            Err(RegistryError::Nothing(problems)) => Ok(Listing {
                images: vec![],
                problems,
            }),
            Err(e) => Err(e),
        }
    }
}

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The config and the manifest of an image with these labels, and its one layer.
pub fn image(labels: &[(&str, &str)]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    image_for("amd64", labels)
}

pub fn image_for(arch: &str, labels: &[(&str, &str)]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let layer = vec![7u8; 1000];
    let labels: BTreeMap<_, _> = labels.iter().copied().collect();
    let config = json!({"architecture": arch, "os": "linux", "created": "2026-12-01T10:00:00Z",
        "config": {"Labels": labels}, "rootfs": {"type": "layers", "diff_ids": [digest(&layer)]}});
    let config = serde_json::to_vec(&config).unwrap();
    let manifest = json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": digest(&config), "size": config.len()},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": digest(&layer), "size": layer.len()}]});
    (config, serde_json::to_vec(&manifest).unwrap(), layer)
}

#[derive(Default)]
pub struct Shelf {
    /// Repository to tag to manifest digest.
    pub tags: BTreeMap<String, BTreeMap<String, String>>,
    pub tags_without_manifest: Vec<(String, String)>,
    pub content: BTreeMap<String, Vec<u8>>,
    pub asked: Vec<String>,
    /// Entries per page; 0 is all.
    pub page: usize,
    /// Where every page of tags says the next one is.
    pub next_page: Option<String>,
    /// Blobs are to be fetched from here.
    pub blobs_at: Option<String>,
    /// The number of the token that is good now.
    pub token: u32,
    pub basic: Option<(String, String)>,
    pub token_realm: Option<String>,
    pub spoil_blobs: bool,
    /// Repositories this account may not read.
    pub closed: Vec<String>,
    /// Tags whose manifest is answered with this status.
    pub sick_tags: BTreeMap<String, u16>,
    /// So many bytes more in the token's answer.
    pub fat_token: usize,
    /// 0 is as it should be.
    pub manifest_status: u16,
    pub hang: bool,
    /// Every question gets this, as from something in front of the registry.
    pub all: Option<(u16, &'static str)>,
}

#[derive(Clone)]
pub struct Fake {
    port: u16,
    shelf: Arc<Mutex<Shelf>>,
}

impl Fake {
    pub async fn start() -> Fake {
        let shelf = Arc::<Mutex<Shelf>>::default();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let app = Router::new().fallback(answer).with_state(shelf.clone());
        tokio::spawn(async move { axum::serve(l, app).await });
        Fake { port, shelf }
    }
    pub fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
    pub fn set(&self, f: impl FnOnce(&mut Shelf)) {
        f(&mut self.shelf.lock().unwrap());
    }
    /// Requests whose path contains `part`.
    pub fn asked(&self, part: &str) -> usize {
        let s = self.shelf.lock().unwrap();
        s.asked.iter().filter(|a| a.contains(part)).count()
    }
    pub fn image(&self, repo: &str, tag: &str, labels: &[(&str, &str)]) -> String {
        let (config, manifest, _) = image(labels);
        self.set(|s| drop(s.content.insert(digest(&config), config)));
        self.manifest(repo, tag, manifest)
    }
    pub fn tag(&self, repo: &str, tag: &str, digest: &str) {
        self.set(|s| {
            let r = s.tags.entry(repo.into()).or_default();
            r.insert(tag.into(), digest.into());
        });
    }
    /// An image for this machine, under no tag.
    pub fn untagged(&self, arch: &str, labels: &[(&str, &str)]) -> String {
        let (config, manifest, _) = image_for(arch, labels);
        let d = digest(&manifest);
        self.set(|s| {
            s.content.insert(digest(&config), config);
            s.content.insert(d.clone(), manifest);
        });
        d
    }
    pub fn manifest(&self, repo: &str, tag: &str, m: Vec<u8>) -> String {
        let d = digest(&m);
        self.set(|s| {
            s.content.insert(d.clone(), m);
            let r = s.tags.entry(repo.into()).or_default();
            r.insert(tag.into(), d.clone());
        });
        d
    }
    pub fn digest_of(&self, repo: &str, tag: &str) -> String {
        self.shelf.lock().unwrap().tags[repo][tag].clone()
    }
}

fn say(status: u16, body: impl Into<Body>) -> Response<Body> {
    let mut r = Response::new(body.into());
    *r.status_mut() = StatusCode::from_u16(status).unwrap();
    r
}

fn page(s: &Shelf, all: Vec<String>, path: &str, query: &str) -> Response<Body> {
    let last = query.split('&').find_map(|q| q.strip_prefix("last="));
    let rest: Vec<_> = all
        .into_iter()
        .filter(|n| last.is_none_or(|l| n.as_str() > l))
        .collect();
    let n = if s.page == 0 { rest.len() } else { s.page };
    let shown: Vec<_> = rest.iter().take(n).cloned().collect();
    let mut r = say(200, json!({"name": "x", "tags": shown}).to_string());
    let more = (rest.len() > n).then(|| format!("{path}?n={n}&last={}", shown[n - 1]));
    if let Some(next) = s.next_page.clone().or(more) {
        let next = format!("<{next}>; rel=\"next\"");
        r.headers_mut().insert(header::LINK, next.parse().unwrap());
    }
    r
}

async fn answer(State(shelf): State<Arc<Mutex<Shelf>>>, req: Request) -> Response<Body> {
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or_default().to_string();
    let hang = {
        let mut s = shelf.lock().unwrap();
        s.asked.push(format!("{} {path}", req.method()));
        s.hang
    };
    if hang {
        std::future::pending::<()>().await;
    }
    let s = shelf.lock().unwrap();
    if let Some((status, words)) = s.all {
        return say(status, words);
    }
    if path == "/token" {
        return say(200, {
            let t = format!("abc{}", s.token);
            // many send it under both names
            json!({"token": t, "access_token": t, "more": "x".repeat(s.fat_token)}).to_string()
        });
    }
    let given = req.headers().get(header::AUTHORIZATION);
    let given = given.and_then(|v| v.to_str().ok()).unwrap_or_default();
    let (wants, ask) = match (&s.basic, &s.token_realm) {
        (Some((u, p)), _) => {
            let b = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
            (format!("Basic {b}"), "Basic realm=\"x\"".to_string())
        }
        (_, Some(realm)) => (
            format!("Bearer abc{}", s.token),
            format!("Bearer realm=\"{realm}\",service=\"x\""),
        ),
        _ => (given.to_string(), String::new()),
    };
    if given != wants {
        let mut r = say(
            401,
            r#"{"errors": [{"code": "UNAUTHORIZED", "message": "no", "detail": null}]}"#,
        );
        r.headers_mut()
            .insert(header::WWW_AUTHENTICATE, ask.parse().unwrap());
        return r;
    }
    let Some(rest) = path.strip_prefix("/v2/") else {
        return say(404, "");
    };
    let none = r#"{"errors": [{"code": "NAME_UNKNOWN", "message": "no", "detail": null}]}"#;
    let closed = |r: &String| rest.starts_with(&format!("{r}/"));
    if s.closed.iter().any(closed) {
        return say(401, none);
    }
    let sick = rest.split_once("/manifests/").map(|(_, t)| t);
    if let Some(status) = sick.and_then(|t| s.sick_tags.get(t)) {
        return say(*status, "");
    }
    if s.manifest_status != 0 && rest.contains("/manifests/") {
        return say(s.manifest_status, "");
    }
    if let Some(repo) = rest.strip_suffix("/tags/list") {
        let Some(tags) = s.tags.get(repo) else {
            return say(404, none);
        };
        let extra = s.tags_without_manifest.iter();
        let extra = extra.filter(|(r, _)| r == repo).map(|(_, t)| t.clone());
        let mut all: Vec<_> = tags.keys().cloned().chain(extra).collect();
        all.sort();
        return page(&s, all, &path, &query);
    }
    let (repo, key, blob) = match (rest.split_once("/manifests/"), rest.split_once("/blobs/")) {
        (Some((r, k)), _) => (r, k, false),
        (_, Some((r, k))) => (r, k, true),
        _ => return say(404, none),
    };
    let d = match key.starts_with("sha256:") {
        true => Some(key.to_string()),
        false => s.tags.get(repo).and_then(|t| t.get(key)).cloned(),
    };
    let Some((d, body)) = d.and_then(|d| s.content.get(&d).map(|b| (d.clone(), b.clone()))) else {
        return say(404, none);
    };
    let kind = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v["mediaType"].as_str().map(str::to_owned))
        .unwrap_or("application/vnd.oci.image.manifest.v1+json".into());
    if let Some(at) = s.blobs_at.as_ref().filter(|_| blob) {
        let mut r = say(307, "");
        r.headers_mut()
            .insert(header::LOCATION, at.parse().unwrap());
        return r;
    }
    let mut body = body;
    if blob && s.spoil_blobs {
        body.push(b' ');
    }
    let empty = req.method() == Method::HEAD;
    let mut r = say(
        200,
        if empty {
            Body::empty()
        } else {
            Body::from(body)
        },
    );
    r.headers_mut()
        .insert("docker-content-digest", d.parse().unwrap());
    r.headers_mut()
        .insert(header::CONTENT_TYPE, kind.parse().unwrap());
    r
}
