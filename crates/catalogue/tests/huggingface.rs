//! Models of the Hugging Face Hub, against a small one in this process that answers as the real one does.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archaic_deploy_catalogue::{HfCfg, HfModel, HuggingFace, ModelSource, SourceError, Token};
use archaic_deploy_core::{Commercial, ModelFile, ModelVersion, Said, VersionAsk};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Response, header};
use futures_util::StreamExt;
use serde_json::{Value, json};

const NAME: &str = "org/reader-8b";
const COMMIT: &str = "0c351dd01ed87e9c1b53cbc748cba10e6187ff3b";
const SHA: &str = "083459756ab4f6e37a2ebbd0c9ab4cebbda7638d2015958dd2a7ac9047588f93";

struct Hub {
    card: Value,
    tree: Vec<Value>,
    files: BTreeMap<String, Vec<u8>>,
    /// Where a file is really fetched from; the Hub answers with a redirect there.
    moved: Option<String>,
    /// Status and `X-Error-Code` for every file.
    refuse: Option<(u16, &'static str)>,
    api_status: u16,
    page: usize,
    next: Option<String>,
    /// Path and query, and what came as `Authorization`.
    asked: Vec<(String, Option<String>)>,
    hang: bool,
}

#[derive(Clone)]
struct Fake {
    port: u16,
    hub: Arc<Mutex<Hub>>,
}

impl Fake {
    async fn start() -> Fake {
        let hub = Hub {
            card: json!({"id": NAME, "sha": COMMIT, "gated": false, "pipeline_tag": "image-text-to-text",
                "tags": ["transformers", "safetensors", "license:mit"], "cardData": {"license": "apache-2.0"},
                "config": {"architectures": ["Reader3ForConditionalGeneration"], "model_type": "reader3"}}),
            tree: vec![
                json!({"type": "directory", "oid": "b4d7", "size": 0, "path": "sub"}),
                json!({"type": "file", "oid": "22ff", "size": 5, "path": "config.json"}),
                json!({"type": "file", "oid": "bd28", "size": 9000, "path": "sub/model.safetensors",
                    "lfs": {"oid": SHA, "size": 9000, "pointerSize": 131}}),
            ],
            files: [
                ("config.json".to_string(), b"{\"a\"}".to_vec()),
                ("sub/model.safetensors".to_string(), vec![b'w'; 9000]),
            ]
            .into(),
            moved: None,
            refuse: None,
            api_status: 200,
            page: 0,
            next: None,
            asked: vec![],
            hang: false,
        };
        let hub = Arc::new(Mutex::new(hub));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let app = Router::new().fallback(answer).with_state(hub.clone());
        tokio::spawn(async move { axum::serve(l, app).await });
        Fake { port, hub }
    }
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    fn set(&self, f: impl FnOnce(&mut Hub)) {
        f(&mut self.hub.lock().unwrap());
    }
    fn asked(&self) -> Vec<(String, Option<String>)> {
        self.hub.lock().unwrap().asked.clone()
    }
}

fn say(status: u16, b: impl Into<Body>) -> Response<Body> {
    let mut r = Response::new(b.into());
    *r.status_mut() = status.try_into().unwrap();
    r
}

async fn answer(State(hub): State<Arc<Mutex<Hub>>>, req: Request) -> Response<Body> {
    let path = req.uri().path().to_string();
    let hang = {
        let mut h = hub.lock().unwrap();
        let auth = req.headers().get(header::AUTHORIZATION);
        let auth = auth.map(|v| v.to_str().unwrap().to_owned());
        h.asked.push((req.uri().to_string(), auth));
        h.hang
    };
    if hang {
        std::future::pending::<()>().await;
    }
    let h = hub.lock().unwrap();
    if path.starts_with("/api/models/") && h.api_status != 200 {
        return say(h.api_status, r#"{"error":"Invalid username or password."}"#);
    }
    if path == format!("/api/models/{NAME}/revision/{COMMIT}") {
        return say(200, h.card.to_string());
    }
    if path == format!("/api/models/{NAME}/tree/{COMMIT}") {
        let q = req.uri().query().unwrap_or_default();
        let from = q.split('&').find_map(|p| p.strip_prefix("cursor="));
        let from: usize = from.map_or(0, |c| c.parse().unwrap());
        let n = if h.page == 0 { h.tree.len() } else { h.page };
        let shown: Vec<_> = h.tree.iter().skip(from).take(n).collect();
        let mut r = say(200, json!(shown).to_string());
        let more =
            (from + n < h.tree.len()).then(|| format!("{path}?recursive=true&cursor={}", from + n));
        if let Some(next) = h.next.clone().or(more) {
            let link = format!("<{next}>; rel=\"next\"");
            r.headers_mut().insert(header::LINK, link.parse().unwrap());
        }
        return r;
    }
    let at = format!("/{NAME}/resolve/{COMMIT}/");
    let file = path.strip_prefix(&at).or(path.strip_prefix("/cdn/"));
    let Some(b) = file.and_then(|f| h.files.get(f)) else {
        return say(404, "");
    };
    if let Some((status, code)) = h.refuse {
        let mut r = say(status, "");
        r.headers_mut()
            .insert("x-error-code", code.parse().unwrap());
        return r;
    }
    if let (Some(to), true) = (&h.moved, path.starts_with(&at)) {
        let mut r = say(302, "");
        let to = format!("{to}/cdn/{}?signed=abc", file.unwrap());
        r.headers_mut()
            .insert(header::LOCATION, to.parse().unwrap());
        return r;
    }
    let range = req
        .headers()
        .get(header::RANGE)
        .and_then(|r| r.to_str().ok());
    match range.and_then(|r| {
        r.strip_prefix("bytes=")?
            .strip_suffix('-')?
            .parse::<usize>()
            .ok()
    }) {
        Some(from) => {
            let mut r = say(206, b[from..].to_vec());
            let of = format!("bytes {from}-{}/{}", b.len() - 1, b.len());
            r.headers_mut()
                .insert(header::CONTENT_RANGE, of.parse().unwrap());
            r
        }
        None => say(200, b.clone()),
    }
}

fn pinned(name: &str, commit: &str) -> HfModel {
    HfModel {
        name: name.into(),
        commit: commit.into(),
    }
}

fn cfg(f: &Fake) -> HfCfg {
    HfCfg {
        url: f.url().parse().unwrap(),
        plain_http: true,
        file_hosts: vec![],
        ..HfCfg::new(vec![pinned(NAME, COMMIT)])
    }
}

fn hub(f: &Fake) -> HuggingFace {
    HuggingFace::new(cfg(f)).unwrap()
}

async fn only(h: &HuggingFace) -> ModelVersion {
    let mut l = h.list().await.unwrap();
    assert!(l.problems.is_empty(), "{:?}", l.problems);
    assert_eq!(l.models.len(), 1);
    l.models.remove(0)
}

async fn all(
    h: &HuggingFace,
    m: &ModelVersion,
    f: &ModelFile,
    from: u64,
) -> Result<Vec<u8>, SourceError> {
    let mut s = h.read(m, f, from).await?;
    let mut b = Vec::new();
    while let Some(c) = s.next().await {
        b.extend_from_slice(&c?);
    }
    Ok(b)
}

#[tokio::test]
async fn the_licence_and_architecture_come_from_the_card() {
    let f = Fake::start().await;
    let h = hub(&f);
    let m = only(&h).await;
    assert_eq!(
        (m.source.as_str(), m.name.as_str(), m.version.as_str()),
        ("huggingface", NAME, COMMIT)
    );
    assert!(m.ready && m.aliases.is_empty());
    let of = |x: &Option<archaic_deploy_core::Fact>| {
        x.as_ref().map(|x| (x.value.clone(), x.from)).unwrap()
    };
    assert_eq!(of(&m.facts.licence), ("apache-2.0".into(), Said::Card));
    assert_eq!(m.facts.may_be_hosted(), Commercial::Yes);
    assert_eq!(of(&m.facts.task), ("image-text-to-text".into(), Said::Card));
    assert_eq!(
        of(&m.facts.architecture),
        ("Reader3ForConditionalGeneration".into(), Said::Card)
    );
    assert_eq!(of(&m.facts.format), ("safetensors".into(), Said::Files));
    assert_eq!(m.facts.size_bytes, Some(9005));
    assert_eq!(
        h.resolve(NAME, &VersionAsk::Exact(COMMIT.into()))
            .await
            .unwrap(),
        m
    );
}

#[tokio::test]
async fn a_card_that_says_little_or_nonsense_still_gives_a_model() {
    let f = Fake::start().await;
    for (card, licence) in [
        (json!({"sha": COMMIT}), None),
        (
            json!({"sha": COMMIT, "tags": 7, "cardData": "x", "config": [], "pipeline_tag": {}}),
            None,
        ),
        // the tag says it where the card does not
        (
            json!({"sha": COMMIT, "tags": [1, "license:cc-by-nc-4.0"]}),
            Some("cc-by-nc-4.0"),
        ),
        // a licence of its own has a name of its own
        (
            json!({"sha": COMMIT, "cardData": {"license": "other", "license_name": "their-licence"}}),
            Some("their-licence"),
        ),
        (
            json!({"sha": COMMIT, "cardData": {"license": ["mit", "apache-2.0"]}}),
            Some("mit, apache-2.0"),
        ),
    ] {
        f.set(|h| h.card = card.clone());
        let m = only(&hub(&f)).await;
        assert_eq!(
            m.facts.licence.map(|l| l.value).as_deref(),
            licence,
            "{card}"
        );
    }
}

#[tokio::test]
async fn the_format_is_that_of_its_weights() {
    let f = Fake::start().await;
    let file = |p: &str| json!({"type": "file", "size": 1, "path": p});
    for (files, format) in [
        (
            vec!["a.safetensors", "a.bin", "x.onnx"],
            Some("safetensors"),
        ),
        (vec!["a.gguf"], Some("gguf")),
        (vec!["a.pth"], Some("torch")),
        (vec!["pytorch_model.bin"], Some("torch")),
        (vec!["m.onnx"], Some("onnx")),
        (vec!["README.md"], None),
    ] {
        f.set(|h| h.tree = files.iter().map(|p| file(p)).collect());
        let m = only(&hub(&f)).await;
        assert_eq!(
            m.facts.format.map(|x| x.value).as_deref(),
            format,
            "{files:?}"
        );
    }
}

#[test]
fn a_commit_that_is_not_40_digits_is_refused() {
    let ok =
        |name: &str, commit: &str| HuggingFace::new(HfCfg::new(vec![pinned(name, commit)])).is_ok();
    assert!(ok(NAME, COMMIT));
    for c in [
        "main",
        "v1.0",
        "0c351dd",
        "",
        &COMMIT.to_uppercase(),
        &format!("{COMMIT}0"),
    ] {
        assert!(!ok(NAME, c), "{c}");
    }
    for n in [
        "reader", "org/", "/x", "org/a/b", "org/..", "../x", "org/a b", "org/a?b", "",
    ] {
        assert!(!ok(n, COMMIT), "{n}");
    }
    let twice = vec![pinned(NAME, COMMIT), pinned(NAME, COMMIT)];
    assert!(HuggingFace::new(HfCfg::new(twice)).is_err());
    assert!(HuggingFace::new(HfCfg::new(vec![])).unwrap().id() == "huggingface");
}

#[tokio::test]
async fn only_what_the_settings_name_is_ever_asked_for() {
    let f = Fake::start().await;
    let h = hub(&f);
    let other = "f171d7baecaf37b5da5a3616d8833b9969753535";
    for (name, ask) in [
        ("org/another", VersionAsk::Exact(COMMIT.into())),
        (NAME, VersionAsk::Exact(other.into())),
        (NAME, VersionAsk::Alias("main".into())),
    ] {
        let r = h.resolve(name, &ask).await;
        assert!(
            matches!(r, Err(SourceError::NotThere(_))),
            "{name} {ask}: {r:?}"
        );
    }
    assert!(f.asked().is_empty());
}

#[tokio::test]
async fn big_files_have_their_sum_and_small_ones_not() {
    let f = Fake::start().await;
    f.set(|h| h.page = 1);
    let h = hub(&f);
    let m = only(&h).await;
    let mut files = h.files(&m).await.unwrap();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let of: Vec<_> = files
        .iter()
        .map(|f| (f.path.as_str(), f.size, f.sha256.as_deref()))
        .collect();
    assert_eq!(
        of,
        [
            ("config.json", 5, None),
            ("sub/model.safetensors", 9000, Some(SHA))
        ]
    );
    assert_eq!(all(&h, &m, &files[0], 0).await.unwrap(), b"{\"a\"}");
    assert_eq!(all(&h, &m, &files[1], 8990).await.unwrap().len(), 10);
    // a commit does not change: asked once
    let before = f.asked().len();
    only(&h).await;
    h.files(&m).await.unwrap();
    assert_eq!(f.asked().len(), before);
}

#[tokio::test]
async fn an_answer_for_another_commit_or_of_odd_files_is_a_problem() {
    let f = Fake::start().await;
    let odd: [&dyn Fn(&mut Hub); 6] = [
        &|h| h.card["sha"] = json!("f171d7baecaf37b5da5a3616d8833b9969753535"),
        &|h| h.card = json!([]),
        &|h| {
            h.tree
                .push(json!({"type": "file", "size": 1, "path": "../../x"}))
        },
        &|h| h.tree.push(json!({"type": "file", "path": "no-size"})),
        &|h| h.tree.push(json!(7)),
        &|h| h.next = Some("https://elsewhere.example/next".into()),
    ];
    let (card, tree) = {
        let h = f.hub.lock().unwrap();
        (h.card.clone(), h.tree.clone())
    };
    for (n, o) in odd.iter().enumerate() {
        f.set(|h| {
            (h.card, h.tree, h.next) = (card.clone(), tree.clone(), None);
            o(h);
        });
        let l = hub(&f).list().await.unwrap();
        assert!(l.models.is_empty(), "{n}");
        assert_eq!(l.problems[0].what, NAME, "{n}");
    }
}

#[tokio::test]
async fn a_redirect_off_the_list_is_not_followed() {
    let f = Fake::start().await;
    let elsewhere = Fake::start().await;
    f.set(|h| h.moved = Some(elsewhere.url()));
    let h = hub(&f);
    let m = only(&h).await;
    let files = h.files(&m).await.unwrap();
    let e = all(&h, &m, &files[1], 0).await.unwrap_err();
    assert!(e.to_string().contains("127.0.0.1"), "it says where to: {e}");
    assert!(
        !e.to_string().contains("signed"),
        "and not the rest of the address: {e}"
    );
    assert!(elsewhere.asked().is_empty());
    // within the Hub itself it is, as for its small files
    f.set(|h| h.moved = Some(String::new()));
    assert_eq!(all(&h, &m, &files[0], 0).await.unwrap().len(), 5);
}

#[tokio::test]
async fn the_token_does_not_travel_with_a_redirect() {
    let f = Fake::start().await;
    let cdn = Fake::start().await;
    f.set(|h| h.moved = Some(cdn.url()));
    let mut c = cfg(&f);
    c.file_hosts = vec!["127.0.0.1".into()];
    c.token = Some(Token::new("hf_s3cret"));
    assert!(!format!("{c:?}").contains("s3cret"));
    let h = HuggingFace::new(c.clone()).unwrap();
    let m = only(&h).await;
    let files = h.files(&m).await.unwrap();
    let big = files.iter().find(|f| f.size == 9000).unwrap();
    assert_eq!(
        all(&h, &m, big, 8999).await.unwrap(),
        b"w",
        "the part is asked for there too"
    );
    assert!(
        f.asked()
            .iter()
            .all(|(_, a)| a.as_deref() == Some("Bearer hf_s3cret"))
    );
    assert_eq!(cdn.asked().len(), 1);
    assert!(cdn.asked()[0].1.is_none(), "{:?}", cdn.asked());
    // nor over an open line
    c.plain_http = false;
    assert!(HuggingFace::new(c).is_err());
}

#[test]
fn a_host_on_the_list_is_one_name_or_all_below_it() {
    let c = HfCfg::new(vec![]);
    let ok = |u: &str| c.may_fetch_from(&u.parse().unwrap());
    assert!(ok("https://us.aws.cdn.hf.co/x"));
    for u in [
        "https://hf.co.evil.example/x",
        "https://us.hf.co.evil.example/x",
        "https://evilhf.co/x",
        "http://us.aws.cdn.hf.co/x",
        "https://elsewhere.example/hf.co",
    ] {
        assert!(!ok(u), "{u}");
    }
}

#[tokio::test]
async fn a_gated_model_says_so() {
    let f = Fake::start().await;
    let h = hub(&f);
    let m = only(&h).await;
    let files = h.files(&m).await.unwrap();
    for status in [401, 403] {
        f.set(|h| h.refuse = Some((status, "GatedRepo")));
        let e = all(&h, &m, &files[0], 0).await.unwrap_err();
        assert!(
            matches!(&e, SourceError::Unusable(w) if w.contains("terms")),
            "{e:?}"
        );
    }
    f.set(|h| h.refuse = Some((401, "RepoNotFound")));
    assert_eq!(
        all(&h, &m, &files[0], 0).await.unwrap_err(),
        SourceError::Refused
    );
}

#[tokio::test]
async fn one_that_is_gone_hides_no_other_and_a_silent_hub_is_an_error() {
    let f = Fake::start().await;
    let mut c = cfg(&f);
    c.models.push(pinned("org/gone", COMMIT));
    let h = HuggingFace::new(c.clone()).unwrap();
    let l = h.list().await.unwrap();
    assert_eq!((l.models.len(), l.problems.len()), (1, 1));
    assert_eq!(l.problems[0].what, "org/gone");
    // the Hub in trouble: no empty list
    for status in [429, 500, 503] {
        f.set(|h| h.api_status = status);
        assert!(
            HuggingFace::new(c.clone()).unwrap().list().await.is_err(),
            "{status}"
        );
        // what was read of a commit stays true
        assert_eq!(h.list().await.unwrap().models.len(), 1);
    }
    f.set(|h| h.hang = true);
    c.timeout = Duration::from_millis(200);
    let r = HuggingFace::new(c).unwrap().list().await;
    assert_eq!(r.unwrap_err(), SourceError::Silent);
}
