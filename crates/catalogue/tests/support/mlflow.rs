//! A small MLflow in this process, with the answers MLflow 3.19 gives, and what must be true of either.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archaic_deploy_catalogue::{ByteStream, ModelSource, SourceError};
use archaic_deploy_core::{Commercial, ModelFile, ModelVersion, Said, VersionAsk, digest_of};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Response, header};
use base64::Engine;
use futures_util::StreamExt;
use serde_json::{Value, json};

pub const RUN: &str = "870cebb170bb4741ad26eb6b191a8ccc";
pub const LOGGED: &str = "m-8bdc6572c6204886a58ce59ecb6c3f84";

pub async fn all(mut s: ByteStream) -> Result<Vec<u8>, SourceError> {
    let mut b = Vec::new();
    while let Some(c) = s.next().await {
        b.extend_from_slice(&c?);
    }
    Ok(b)
}

pub fn exact(v: &str) -> VersionAsk {
    VersionAsk::Exact(v.into())
}

/// `lines-htr` has version 1 (files of a run, `@inference`) and 2 (a logged model); `empty-one` has none.
pub async fn is_as_seeded(s: &dyn ModelSource) {
    let l = s.list().await.unwrap();
    assert!(l.problems.is_empty(), "{:?}", l.problems);
    let at = |l: &[ModelVersion], v: &str| l.iter().find(|m| m.version == v).unwrap().clone();
    assert_eq!(l.models.len(), 2);
    let (one, two) = (at(&l.models, "1"), at(&l.models, "2"));
    for m in [&one, &two] {
        assert_eq!(
            (m.source.as_str(), m.name.as_str()),
            ("mlflow", "lines-htr")
        );
        assert!(m.created.unwrap() > 1_700_000_000 && m.created.unwrap() < 10_000_000_000);
        // a tag of the model holds for its versions, a tag of the version goes first
        assert_eq!(m.facts.task.as_ref().unwrap().value, "line-reading");
        assert_eq!(m.facts.task.as_ref().unwrap().from, Said::Tag);
        assert_eq!(m.facts.may_be_hosted(), Commercial::Yes);
        assert_eq!(m.facts.size_bytes, Some(9002));
    }
    assert_eq!(one.facts.format.as_ref().unwrap().value, "torch");
    assert_eq!(two.facts.format.as_ref().unwrap().value, "onnx");
    assert_eq!(one.aliases, ["inference"]);
    assert!(two.aliases.is_empty());
    assert_eq!(one.measures.len(), 1);
    assert_eq!(
        (one.measures[0].name.as_str(), one.measures[0].value),
        ("val_cer", 0.05)
    );

    // the same from the list and asked for by itself
    assert_eq!(s.resolve("lines-htr", &exact("2")).await.unwrap(), two);
    for (alias, v) in [("inference", &one), ("latest", &two)] {
        let m = s
            .resolve("lines-htr", &VersionAsk::Alias(alias.into()))
            .await;
        assert_eq!(&m.unwrap(), v, "{alias}");
    }
    let no = |r: Result<ModelVersion, SourceError>, word: &str| match r {
        Err(SourceError::NotThere(w)) => assert!(w.contains(word), "{w}"),
        r => panic!("{r:?}"),
    };
    no(
        s.resolve("lines-htr", &VersionAsk::Alias("gone".into()))
            .await,
        "@gone",
    );
    no(s.resolve("lines-htr", &exact("9")).await, "9");
    no(s.resolve("nobody", &exact("1")).await, "nobody");
    no(
        s.resolve("empty-one", &VersionAsk::Alias("latest".into()))
            .await,
        "empty-one",
    );

    for (m, first) in [(&one, b'1'), (&two, b'2')] {
        let mut f = s.files(m).await.unwrap();
        f.sort_by(|a, b| a.path.cmp(&b.path));
        let of: Vec<_> = f.iter().map(|f| (f.path.as_str(), f.size)).collect();
        assert_eq!(of, [("model.pt", 9000), ("sub/config.json", 2)]);
        let whole = all(s.read(m, &f[0], 0).await.unwrap()).await.unwrap();
        assert_eq!((whole.len(), whole[0]), (9000, first));
        // on from where a broken transfer stopped
        let rest = all(s.read(m, &f[0], 8990).await.unwrap()).await.unwrap();
        assert_eq!(rest, whole[8990..]);
        let deep = all(s.read(m, &f[1], 0).await.unwrap()).await;
        assert_eq!(deep.unwrap(), b"{}");
        for bad in ["nothing.pt", "../x"] {
            assert!(s.read(m, &file(bad, 1), 0).await.is_err(), "{bad}");
        }
        // MLflow gives no sums: not pinned until somebody read it once
        assert!(digest_of(&f).is_err());
    }
}

pub fn file(path: &str, size: u64) -> ModelFile {
    ModelFile {
        path: path.into(),
        size,
        sha256: None,
    }
}

/// `v`, 9000 times.
pub fn weights(v: u8) -> Vec<u8> {
    vec![v; 9000]
}

pub struct Shelf {
    pub models: Vec<Value>,
    pub versions: Vec<Value>,
    /// The artifact paths of the runs and logged models, `<id>/<path>`.
    pub files: BTreeMap<String, Vec<u8>>,
    pub asked: Vec<String>,
    /// Entries per page; 0 is as many as asked for.
    pub page: usize,
    pub basic: Option<(String, String)>,
    /// Answers with the whole file whatever part is asked for.
    pub no_ranges: bool,
    /// Ids whose run or logged model answers 500.
    pub sick: Vec<String>,
    /// Runs that MLflow never answers for.
    pub silent: Vec<String>,
    /// With which `raw` is answered; 0 is 200.
    pub raw_status: u16,
    pub metrics: Value,
    /// Where the run says that its files are, and where the logged model does.
    pub artifact_uri: String,
    pub logged_uri: String,
    pub redirect_files: Option<String>,
    pub hang: bool,
    /// Every answer of the API is this instead.
    pub raw: Option<String>,
    /// How long the answer about a run takes.
    pub slow_runs: Duration,
    /// What stands in `Content-Range` instead of the truth.
    pub wrong_range: Option<String>,
}

pub fn version(v: &str, source: &str, run: &str) -> Value {
    json!({"name": "lines-htr", "version": v, "creation_timestamp": 1798047334031u64,
           "last_updated_timestamp": 1798047334031u64, "current_stage": "None", "description": "",
           "source": source, "run_id": run, "status": "READY", "run_link": ""})
}

#[derive(Clone)]
pub struct Fake {
    port: u16,
    shelf: Arc<Mutex<Shelf>>,
}

impl Fake {
    pub async fn start() -> Fake {
        let tag = |k: &str, v: &str| json!([{"key": k, "value": v}]);
        let mut one = version("1", &format!("runs:/{RUN}/model"), RUN);
        one["tags"] = tag("archaic.format", "torch");
        let mut two = version("2", &format!("models:/{LOGGED}"), RUN);
        two["tags"] = tag("archaic.format", "onnx");
        let files = [
            (format!("{RUN}/model/model.pt"), weights(b'1')),
            (format!("{RUN}/model/sub/config.json"), b"{}".to_vec()),
            (format!("{RUN}/other.txt"), b"not the model's".to_vec()),
            (format!("{LOGGED}/model.pt"), weights(b'2')),
            (format!("{LOGGED}/sub/config.json"), b"{}".to_vec()),
        ];
        let shelf = Shelf {
            artifact_uri: format!("mlflow-artifacts:/0/{RUN}/artifacts"),
            logged_uri: format!("mlflow-artifacts:/0/models/{LOGGED}/artifacts"),
            models: vec![
                json!({"name": "empty-one", "creation_timestamp": 1}),
                json!({"name": "lines-htr", "creation_timestamp": 1,
                    "tags": [{"key": "archaic.task", "value": "line-reading"}, {"key": "archaic.licence", "value": "Apache-2.0"},
                             {"key": "archaic.format", "value": "of-the-model"}],
                    "aliases": [{"alias": "inference", "version": "1"}]}),
            ],
            versions: vec![two, one],
            files: files.into_iter().collect(),
            asked: vec![],
            page: 0,
            basic: None,
            no_ranges: false,
            sick: vec![],
            silent: vec![],
            raw_status: 0,
            metrics: json!([{"key": "val_cer", "value": 0.05, "timestamp": 1, "step": 0}]),
            redirect_files: None,
            hang: false,
            raw: None,
            slow_runs: Duration::ZERO,
            wrong_range: None,
        };
        let shelf = Arc::new(Mutex::new(shelf));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let app = Router::new().fallback(answer).with_state(shelf.clone());
        tokio::spawn(async move { axum::serve(l, app).await });
        Fake { port, shelf }
    }
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    pub fn set(&self, f: impl FnOnce(&mut Shelf)) {
        f(&mut self.shelf.lock().unwrap());
    }
    /// Takes a file away and gives it back.
    pub fn taken(&self, path: &str) -> Vec<u8> {
        self.shelf.lock().unwrap().files.remove(path).unwrap()
    }
    pub fn asked(&self) -> Vec<String> {
        self.shelf.lock().unwrap().asked.clone()
    }
}

fn say(status: u16, v: impl Into<Body>) -> Response<Body> {
    let mut r = Response::new(v.into());
    *r.status_mut() = status.try_into().unwrap();
    r
}

fn gone(what: &str) -> Response<Body> {
    let v =
        json!({"error_code": "RESOURCE_DOES_NOT_EXIST", "message": format!("{what} not found")});
    say(404, v.to_string())
}

fn page(s: &Shelf, all: Vec<Value>, q: &BTreeMap<String, String>, key: &str) -> Response<Body> {
    let from: usize = q.get("page_token").map_or(0, |t| t.parse().unwrap());
    let asked: usize = q.get("max_results").map_or(100, |n| n.parse().unwrap());
    let n = if s.page == 0 { asked } else { s.page };
    let shown: Vec<_> = all.iter().skip(from).take(n).cloned().collect();
    // MLflow leaves an empty list out
    let mut v = if shown.is_empty() {
        json!({})
    } else {
        json!({key: shown})
    };
    if from + n < all.len() {
        v["next_page_token"] = json!((from + n).to_string());
    }
    say(200, v.to_string())
}

/// What stands in the folder `dir` of the run or logged model `id`.
fn folder(s: &Shelf, id: &str, dir: &str) -> Response<Body> {
    let base = if dir.is_empty() {
        format!("{id}/")
    } else {
        format!("{id}/{dir}/")
    };
    let mut seen: BTreeMap<String, Value> = BTreeMap::new();
    for (p, b) in &s.files {
        let Some(rest) = p.strip_prefix(&base) else {
            continue;
        };
        let name = rest.split('/').next().unwrap();
        let path = p[id.len() + 1..p.len() - rest.len() + name.len()].to_string();
        let v = match rest.contains('/') {
            true => json!({"path": path, "is_dir": true}),
            // as MLflow lists it: a size of zero is left out
            false if b.is_empty() => json!({"path": path, "is_dir": false}),
            false => json!({"path": path, "is_dir": false, "file_size": b.len()}),
        };
        seen.insert(path, v);
    }
    let files: Vec<_> = seen.into_values().collect();
    say(
        200,
        json!({"root_uri": "mlflow-artifacts:/0/x/artifacts", "files": files}).to_string(),
    )
}

async fn answer(State(shelf): State<Arc<Mutex<Shelf>>>, req: Request) -> Response<Body> {
    let path = req.uri().path().to_string();
    let q: BTreeMap<String, String> =
        url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let (hang, slow) = {
        let mut s = shelf.lock().unwrap();
        s.asked.push(format!("{} {}", req.method(), req.uri()));
        let run = req.uri().path().ends_with("runs/get");
        let uri = req.uri().to_string();
        let silent = run && s.silent.iter().any(|id| uri.contains(id.as_str()));
        (
            s.hang || silent,
            if run { s.slow_runs } else { Duration::ZERO },
        )
    };
    tokio::time::sleep(slow).await;
    if hang {
        std::future::pending::<()>().await;
    }
    let s = shelf.lock().unwrap();
    if let Some((u, p)) = &s.basic {
        let b = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
        let given = req.headers().get(header::AUTHORIZATION);
        if given.is_none_or(|g| g != format!("Basic {b}").as_str()) {
            return say(401, "You are not authenticated.");
        }
    }
    let get = |k: &str| q.get(k).cloned().unwrap_or_default();
    let model = |n: &str| s.models.iter().find(|m| m["name"] == n).cloned();
    let one = |name: &str, v: &str| {
        let mut found = s
            .versions
            .iter()
            .find(|x| x["name"] == name && x["version"] == v)
            .cloned()?;
        let aliases = model(name)?["aliases"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let of = aliases
            .iter()
            .filter(|a| a["version"] == v)
            .map(|a| a["alias"].clone());
        found["aliases"] = of.collect();
        Some(found)
    };
    let sick = |id: &str| s.sick.iter().any(|x| x == id);
    let api = path.strip_prefix("/api/2.0/mlflow/").unwrap_or_default();
    if let (Some(raw), false) = (&s.raw, api.is_empty()) {
        return say(
            if s.raw_status == 0 { 200 } else { s.raw_status },
            raw.clone(),
        );
    }
    if let Some((id, "artifacts/directories")) = api
        .strip_prefix("logged-models/")
        .and_then(|r| r.split_once('/'))
    {
        if sick(id) {
            return say(500, "{}");
        }
        return folder(&s, id, &get("artifact_directory_path"));
    }
    if let Some(id) = api.strip_prefix("logged-models/") {
        if sick(id) {
            return say(500, "{}");
        }
        let uri = s.logged_uri.clone();
        return match id == LOGGED {
            true => say(
                200,
                json!({"model": {"info": {"model_id": id, "artifact_uri": uri}}}).to_string(),
            ),
            false => gone("Logged Model"),
        };
    }
    match api {
        "registered-models/search" => return page(&s, s.models.clone(), &q, "registered_models"),
        "model-versions/search" => {
            let f = get("filter");
            let of =
                |v: &&Value| f.is_empty() || f == format!("name='{}'", v["name"].as_str().unwrap());
            let all = s.versions.iter().filter(of).cloned().collect();
            return page(&s, all, &q, "model_versions");
        }
        "registered-models/get" => {
            return match model(&get("name")) {
                Some(m) => say(200, json!({"registered_model": m}).to_string()),
                None => gone("Registered Model"),
            };
        }
        "registered-models/alias" => {
            let Some(m) = model(&get("name")) else {
                return gone("Registered Model");
            };
            let all = m["aliases"].as_array().cloned().unwrap_or_default();
            let v = all.iter().find(|a| a["alias"] == get("alias"));
            return match v.and_then(|v| one(&get("name"), v["version"].as_str().unwrap())) {
                Some(v) => say(200, json!({"model_version": v}).to_string()),
                None => say(
                    400,
                    json!({"error_code": "INVALID_PARAMETER_VALUE", "message": "alias not found"})
                        .to_string(),
                ),
            };
        }
        "model-versions/get" => {
            return match one(&get("name"), &get("version")) {
                Some(v) => say(200, json!({"model_version": v}).to_string()),
                None => gone("Model Version"),
            };
        }
        "runs/get" => {
            let id = get("run_id");
            if sick(&id) {
                return say(500, "{}");
            }
            if id != RUN {
                return gone("Run");
            }
            let uri = &s.artifact_uri;
            return say(200, json!({"run": {"info": {"run_id": RUN, "artifact_uri": uri}, "data": {"metrics": s.metrics}}}).to_string());
        }
        "artifacts/list" => {
            let id = get("run_id");
            if sick(&id) {
                return say(500, "{}");
            }
            return folder(&s, &id, &get("path"));
        }
        _ => {}
    }
    let key = if path == "/get-artifact" {
        format!("{}/{}", get("run_uuid"), get("path"))
    } else if let Some(id) = path
        .strip_prefix("/ajax-api/2.0/mlflow/logged-models/")
        .and_then(|r| r.strip_suffix("/artifacts/files"))
    {
        format!("{id}/{}", get("artifact_file_path"))
    } else {
        return say(404, "");
    };
    if let Some(to) = &s.redirect_files {
        let mut r = say(302, "");
        r.headers_mut()
            .insert(header::LOCATION, to.parse().unwrap());
        return r;
    }
    let Some(b) = s.files.get(&key) else {
        return gone("artifact");
    };
    let range = req
        .headers()
        .get(header::RANGE)
        .and_then(|r| r.to_str().ok());
    let from = range.and_then(|r| {
        r.strip_prefix("bytes=")?
            .strip_suffix('-')?
            .parse::<usize>()
            .ok()
    });
    match from {
        Some(from) if !s.no_ranges => {
            let mut r = say(206, b[from..].to_vec());
            let of = format!("bytes {from}-{}/{}", b.len() - 1, b.len());
            let of = s.wrong_range.clone().unwrap_or(of);
            r.headers_mut()
                .insert(header::CONTENT_RANGE, of.parse().unwrap());
            r
        }
        _ => say(200, b.clone()),
    }
}
