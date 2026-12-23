//! Models of the Hugging Face Hub, against a small one in this process that answers as the real one does.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archaic_deploy_catalogue::{
    HfCfg, HfModel, HuggingFace, Kind, ModelSource, SourceError, Token,
};
use archaic_deploy_core::{Commercial, ModelFile, ModelVersion, OwnCode, Said, VersionAsk};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Response, header};
use futures_util::StreamExt;
use serde_json::{Value, json};

const NAME: &str = "org/reader-8b";
const COMMIT: &str = "0c351dd01ed87e9c1b53cbc748cba10e6187ff3b";
const SHA: &str = "083459756ab4f6e37a2ebbd0c9ab4cebbda7638d2015958dd2a7ac9047588f93";

/// `printf '{"a"}' | git hash-object --stdin`
const GIT: &str = "d857aa37c1fc02f15f98afe5f965f30048a32dbc";

struct Hub {
    card: Value,
    tree: Vec<Value>,
    files: BTreeMap<String, Vec<u8>>,
    /// Where a file is really fetched from; the Hub answers with a redirect there.
    moved: Option<String>,
    /// Status and `X-Error-Code` for every file.
    refuse: Option<(u16, &'static str)>,
    api_status: u16,
    api_heads: Vec<(&'static str, String)>,
    /// Questions for this model get a 429.
    quiet_for: Option<&'static str>,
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
                json!({"type": "file", "oid": GIT, "size": 5, "path": "config.json"}),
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
            api_heads: vec![],
            quiet_for: None,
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
        let mut r = say(h.api_status, r#"{"error":"Invalid username or password."}"#);
        for (k, v) in &h.api_heads {
            r.headers_mut().insert(*k, v.parse().unwrap());
        }
        return r;
    }
    if h.quiet_for.is_some_and(|m| path.contains(m)) {
        return say(429, "");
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
    if path.starts_with("/api/models/") {
        let mut r = say(404, r#"{"error":"Repository not found"}"#);
        r.headers_mut()
            .insert("x-error-code", "RepoNotFound".parse().unwrap());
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
    HfModel::new(name, commit)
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
    assert_eq!(l.problems[0].kind, Kind::Gone);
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

/// `list` says an error then, so whoever keeps the last good reading keeps it.
#[tokio::test]
async fn a_token_that_is_no_longer_good_does_not_empty_the_list() {
    let f = Fake::start().await;
    f.set(|h| h.api_status = 401);
    let mut c = cfg(&f);
    // without an account it is how the Hub speaks of a model that is not there
    let l = HuggingFace::new(c.clone()).unwrap().list().await.unwrap();
    assert_eq!((l.models.len(), l.problems.len()), (0, 1));
    assert_eq!(l.problems[0].kind, Kind::Unread, "it need not be so");
    c.token = Some(Token::new("hf_expired"));
    let r = HuggingFace::new(c).unwrap().list().await;
    assert_eq!(r.unwrap_err(), SourceError::Refused);
}

fn tree(files: &[&str]) -> Vec<Value> {
    let file = |p: &&str| json!({"type": "file", "size": 1, "path": p});
    files.iter().map(file).collect()
}

/// Weights of another kind and code can run when a program loads the model, so they stay where they are.
#[tokio::test]
async fn only_what_its_format_needs_is_handed_over() {
    let f = Fake::start().await;
    let all = [
        "LICENSE",
        "README.md",
        "config.json",
        "logo.png",
        "model.safetensors",
        "modeling_x.py",
        "onnx/model.onnx",
        "pytorch_model.bin",
        "run.sh",
        "sub/tokenizer.model",
        "training_args.bin",
        "x.pkl",
    ];
    f.set(|h| {
        h.tree = tree(&all);
        h.card["config"]["auto_map"] = json!({"AutoModel": "modeling_x.X"});
    });
    let with = async |change: &dyn Fn(&mut HfModel)| {
        let mut c = cfg(&f);
        change(&mut c.models[0]);
        let h = HuggingFace::new(c).unwrap();
        let m = only(&h).await;
        let files = h.files(&m).await.unwrap();
        assert_eq!(m.facts.size_bytes, Some(files.len() as u64));
        // and nothing else can be asked for by its name
        let other = ModelFile {
            path: "x.pkl".into(),
            size: 1,
            sha256: None,
        };
        let before = f.asked().len();
        let r = h.read(&m, &other, 0).await;
        assert!(matches!(r, Err(SourceError::NotThere(_))));
        assert_eq!(f.asked().len(), before, "the Hub is not even asked");
        let files: Vec<String> = files.into_iter().map(|f| f.path).collect();
        (files, m.facts.pickle, m.facts.own_code)
    };
    let beside = ["LICENSE", "README.md", "config.json"];
    let of = |more: &[&str]| -> Vec<String> {
        let mut v = [&beside[..], more, &["sub/tokenizer.model"]].concat();
        v.sort();
        v.into_iter().map(str::to_owned).collect()
    };
    let left = Some(OwnCode::LeftOut);
    let (files, pickle, code) = with(&|_| {}).await;
    assert_eq!(
        (files, pickle, code),
        (of(&["model.safetensors"]), Some(false), left)
    );
    let (files, _, code) = with(&|m| m.code = true).await;
    let two = of(&["model.safetensors", "modeling_x.py"]);
    assert_eq!((files, code), (two, Some(OwnCode::HandedOver)));
    let (files, pickle, _) = with(&|m| m.format = Some("torch".into())).await;
    assert_eq!((files, pickle), (of(&["pytorch_model.bin"]), Some(true)));
    let mut c = cfg(&f);
    c.models[0].format = Some("pickle".into());
    assert!(HuggingFace::new(c).is_err());
    // the code may lie in another repository
    f.set(|h| h.tree = tree(&["model.safetensors"]));
    assert_eq!(with(&|m| m.code = true).await.2, left);
    f.set(|h| h.card["config"] = json!({}));
    assert_eq!(with(&|_| {}).await.2, Some(OwnCode::None));
}

#[tokio::test]
async fn one_without_weights_we_know_is_listed_and_not_handed_over() {
    let f = Fake::start().await;
    f.set(|h| h.tree = tree(&["README.md", "weights.h5", "training_args.bin"]));
    let h = hub(&f);
    let m = only(&h).await;
    assert_eq!((&m.facts.format, m.facts.size_bytes), (&None, None));
    let e = h.files(&m).await.unwrap_err();
    assert!(
        matches!(&e, SourceError::Unusable(w) if w.contains("no weights")),
        "{e}"
    );
}

#[tokio::test]
async fn the_list_says_that_a_model_is_gated() {
    let f = Fake::start().await;
    for (says, gated) in [
        (json!(false), false),
        (json!("auto"), true),
        (json!("manual"), true),
    ] {
        f.set(|h| h.card["gated"] = says);
        assert_eq!(only(&hub(&f)).await.facts.gated, Some(gated));
    }
    // and where even its card is closed
    f.set(|h| {
        h.api_status = 403;
        h.api_heads = vec![("x-error-code", "GatedRepo".into())];
    });
    let l = hub(&f).list().await.unwrap();
    assert!(l.problems[0].why.contains("terms"), "{:?}", l.problems);
    assert_eq!(l.problems[0].kind, Kind::Unread);
}

#[tokio::test]
async fn one_with_a_new_name_is_named_with_it_and_hides_no_other() {
    let f = Fake::start().await;
    f.set(|h| {
        h.api_status = 307;
        let to = format!("/api/models/neworg/reader-9b/revision/{COMMIT}");
        h.api_heads = vec![("location", to)];
    });
    let l = hub(&f).list().await.unwrap();
    assert_eq!(l.problems[0].what, NAME);
    assert!(
        l.problems[0].why.contains("neworg/reader-9b"),
        "{:?}",
        l.problems
    );
    assert_eq!(l.problems[0].kind, Kind::Unread, "it is still there");
    // what cannot be a name is not repeated
    f.set(|h| h.api_heads = vec![("location", "/api/models/<b>/x/revision/1".into())]);
    let l = hub(&f).list().await.unwrap();
    assert!(
        l.problems[0].why.contains("sends us on"),
        "{:?}",
        l.problems
    );
}

#[tokio::test]
async fn a_hub_that_wants_quiet_gets_it() {
    let f = Fake::start().await;
    for (head, says, secs) in [
        ("retry-after", "30", "30 s"),
        ("ratelimit", "\"api\";r=0;t=30", "30 s"),
        ("retry-after", "tomorrow", "60 s"),
        ("retry-after", "99999999", "3600 s"),
    ] {
        f.set(|h| {
            h.api_status = 429;
            h.api_heads = vec![(head, says.into())];
        });
        let h = hub(&f);
        let e = h.list().await.unwrap_err().to_string();
        // a second may have passed
        let less = secs.replace("30 s", "29 s");
        let told = e.contains(&format!("for {secs}")) || e.contains(&format!("for {less}"));
        assert!(told, "{says}: {e}");
        let before = f.asked().len();
        f.set(|h| h.api_status = 200);
        assert!(h.list().await.is_err());
        assert_eq!(f.asked().len(), before, "not asked again before then");
    }
    // and then it is asked again
    f.set(|h| {
        h.api_status = 429;
        h.api_heads = vec![("retry-after", "1".into())];
    });
    let h = hub(&f);
    h.list().await.unwrap_err();
    f.set(|h| h.api_status = 200);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(h.list().await.unwrap().models.len(), 1);
}

#[tokio::test]
async fn a_small_file_is_checked_against_the_sum_that_git_has() {
    let f = Fake::start().await;
    let h = hub(&f);
    let m = only(&h).await;
    let files = h.files(&m).await.unwrap();
    let small = files.iter().find(|f| f.size == 5).unwrap();
    assert_eq!(all(&h, &m, small, 0).await.unwrap(), b"{\"a\"}");
    // as long, and another
    f.set(|h| {
        h.files
            .insert("config.json".into(), b"{\"b\"}".to_vec())
            .map_or((), drop)
    });
    let e = all(&h, &m, small, 0).await.unwrap_err();
    assert!(e.to_string().contains("not the file of that commit"), "{e}");
}

/// After a restart: one model was read, then the Hub wants quiet. The second may still be there.
#[tokio::test]
async fn one_that_was_not_asked_for_is_not_gone() {
    let f = Fake::start().await;
    let mut c = cfg(&f);
    c.models.push(pinned("org/second", COMMIT));
    f.set(|h| h.quiet_for = Some("org/second"));
    let l = HuggingFace::new(c).unwrap().list().await.unwrap();
    assert_eq!((l.models.len(), l.problems.len()), (1, 1));
    assert_eq!(
        (l.problems[0].what.as_str(), l.problems[0].kind),
        ("org/second", Kind::Unread)
    );
}

#[tokio::test]
async fn a_list_of_files_that_is_cut_makes_no_model_gone() {
    let f = Fake::start().await;
    let next = format!("/api/models/{NAME}/tree/{COMMIT}?recursive=true&cursor=0");
    f.set(|h| h.next = Some(next));
    let l = hub(&f).list().await.unwrap();
    assert_eq!(l.problems[0].kind, Kind::Unread, "{:?}", l.problems);
    // a 404 of something in between is no word about the model, and the Hub's own is
    f.set(|h| (h.next, h.api_status) = (None, 404));
    let l = hub(&f).list().await.unwrap();
    assert_eq!(l.problems[0].kind, Kind::Unread);
    f.set(|h| h.api_heads = vec![("x-error-code", "RepoNotFound".into())]);
    let l = hub(&f).list().await.unwrap();
    assert_eq!(l.problems[0].kind, Kind::Gone);
}
