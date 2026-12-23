mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use archaic_deploy_core::*;
use archaic_deploy_server::{BuildError, build_hosts, build_manager, router};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const MODEL: &str = "Qwen/Qwen3-VL-8B-Instruct";
const KEY: &str = "operator-key";

struct Rig {
    host: Arc<FakeHost>,
    probe: Arc<FakeProbe>,
    mgr: Arc<Manager>,
    app: Router,
}

fn rig() -> Rig {
    let host = Arc::new(FakeHost::new());
    host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 24000,
        holders: vec![],
    }]);
    let probe = Arc::new(FakeProbe::new());
    let here = HostName::try_new("here").unwrap();
    let mgr = Arc::new(Manager::new(
        BTreeMap::from([(here.clone(), host.clone() as Arc<dyn Host>)]),
        BTreeMap::from([(here, HostSpec::Local)]),
        probe.clone(),
        Arc::new(FakeClock::new(1000)),
        Timing::default(),
    ));
    let app = router(mgr.clone(), KEY.into());
    Rig {
        host,
        probe,
        mgr,
        app,
    }
}

fn dep(name: &str, port: u16, util: f64) -> Value {
    json!({
        "name": name, "service": "vllm", "image": "v/v:1",
        "settings": {"model": MODEL, "max_model_len": 49152, "gpu_memory_utilization": util},
        "placement": {"host": "here", "gpu": 0, "port": port, "bind": "127.0.0.1"},
        "policy": "on_demand"
    })
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, String) {
    call_with(app, method, uri, body, Some(KEY)).await
}

async fn call_with(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    key: Option<&str>,
) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(k) = key {
        req = req.header("authorization", format!("Bearer {k}"));
    }
    let req = req
        .header("content-type", "application/json")
        .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn j(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

#[tokio::test]
async fn list_returns_statuses() {
    let r = rig();
    assert_eq!(call(&r.app, "GET", "/v1/deployments", None).await.1, "[]");
    call(
        &r.app,
        "POST",
        "/v1/deployments",
        Some(dep("qwen", 8300, 0.5)),
    )
    .await;
    let (s, body) = call(&r.app, "GET", "/v1/deployments", None).await;
    assert_eq!(s, StatusCode::OK);
    let v = j(&body);
    assert_eq!(v[0]["name"], "qwen");
    assert_eq!(v[0]["state"], "starting");
}

#[tokio::test]
async fn post_deployment_starts_it_and_returns_201() {
    let r = rig();
    let (s, body) = call(
        &r.app,
        "POST",
        "/v1/deployments",
        Some(dep("qwen", 8300, 0.5)),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(j(&body)["state"], "starting");
    assert_eq!(r.host.started().len(), 1);
    let (s, _) = call(&r.app, "GET", "/v1/deployments/qwen", None).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn fit_refusal_is_409_with_holder_name() {
    let r = rig();
    r.host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 2000,
        holders: vec![GpuHolder {
            pid: Some(7),
            name: "other-job".into(),
            used_mib: 22000,
            container: None,
        }],
    }]);
    let (s, body) = call(
        &r.app,
        "POST",
        "/v1/deployments",
        Some(dep("qwen", 8300, 0.5)),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let v = j(&body);
    assert_eq!(v["code"], "fit_refused");
    assert!(v["error"].as_str().unwrap().contains("other-job"), "{body}");
}

#[tokio::test]
async fn config_error_is_422() {
    let r = rig();
    let mut d = dep("qwen", 8300, 0.5);
    d["placement"]["host"] = json!("nowhere");
    let (s, body) = call(&r.app, "POST", "/v1/deployments", Some(d)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(j(&body)["code"], "unknown_host");
    let (s, body) = call(&r.app, "POST", "/v1/deployments", Some(json!({"x": 1}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(j(&body)["code"], "bad_request");
}

#[tokio::test]
async fn unknown_deployment_is_404() {
    let r = rig();
    for (m, u) in [
        ("GET", "/v1/deployments/nope"),
        ("POST", "/v1/deployments/nope/start"),
        ("POST", "/v1/deployments/nope/stop"),
        ("GET", "/v1/deployments/nope/logs"),
        ("GET", "/v1/deployments/Not%20A%20Name"),
    ] {
        let (s, body) = call(&r.app, m, u, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{m} {u}");
        assert_eq!(j(&body)["code"], "unknown_deployment");
    }
}

#[tokio::test]
async fn stop_then_status_is_stopped() {
    let r = rig();
    call(
        &r.app,
        "POST",
        "/v1/deployments",
        Some(dep("qwen", 8300, 0.5)),
    )
    .await;
    let (s, body) = call(&r.app, "POST", "/v1/deployments/qwen/stop", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(j(&body)["state"], "stopped");
    let (_, body) = call(&r.app, "GET", "/v1/deployments/qwen", None).await;
    assert_eq!(j(&body)["state"], "stopped");
    let (s, body) = call(&r.app, "POST", "/v1/deployments/qwen/start", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(j(&body)["state"], "starting");
}

#[tokio::test]
async fn logs_are_plain_text() {
    let r = rig();
    r.host.set_logs(&["a", "b", "c"]);
    call(
        &r.app,
        "POST",
        "/v1/deployments",
        Some(dep("qwen", 8300, 0.5)),
    )
    .await;
    let req = Request::get("/v1/deployments/qwen/logs?tail=2")
        .header("authorization", format!("Bearer {KEY}"))
        .body(Body::empty())
        .unwrap();
    let res = r.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        res.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"b\nc");
    let (s, _) = call(&r.app, "GET", "/v1/deployments/qwen/logs?tail=x", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

async fn make_ready(r: &Rig) {
    call(
        &r.app,
        "POST",
        "/v1/deployments",
        Some(dep("qwen", 8300, 0.5)),
    )
    .await;
    let ok = Some(HealthReport {
        ok: true,
        model: None,
    });
    let seen = |models| Observed {
        health: ok.clone(),
        models,
    };
    r.probe.set("http://127.0.0.1:8300", seen(None));
    r.mgr.reconcile().await;
    r.probe.set(
        "http://127.0.0.1:8300",
        seen(Some(vec![ModelEntry {
            id: MODEL.into(),
            max_model_len: Some(49152),
        }])),
    );
    r.mgr.reconcile().await;
    assert_eq!(
        r.mgr
            .status(&DeploymentName::try_new("qwen").unwrap())
            .unwrap()
            .state,
        State::Ready
    );
}

#[tokio::test]
async fn resolve_returns_endpoint_for_a_ready_deployment() {
    let r = rig();
    make_ready(&r).await;
    let need = json!({"service": "vllm", "model": MODEL, "min_context": 32768, "wait_secs": 0});
    let (s, body) = call(&r.app, "POST", "/v1/needs/resolve", Some(need)).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v = j(&body);
    assert_eq!(v["name"], "qwen");
    assert_eq!(v["url"], "http://127.0.0.1:8300/");
}

#[tokio::test]
async fn resolve_mismatch_is_409_naming_the_model() {
    let r = rig();
    make_ready(&r).await;
    let need = json!({"service": "vllm", "model": "Other/Model"});
    let (s, body) = call(&r.app, "POST", "/v1/needs/resolve", Some(need)).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let v = j(&body);
    assert_eq!(v["code"], "mismatch");
    assert!(
        v["error"].as_str().unwrap().contains("Other/Model"),
        "{body}"
    );
}

#[tokio::test]
async fn no_key_is_401() {
    let r = rig();
    for key in [None, Some("wrong"), Some("operator-ke")] {
        let (s, body) = call_with(&r.app, "GET", "/v1/deployments", None, key).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert_eq!(j(&body)["code"], "unauthorized");
    }
    let (s, _) = call_with(&r.app, "POST", "/v1/needs/resolve", Some(json!({})), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn build_manager_names_the_missing_key_variable() {
    let file = DeploymentsFile::from_yaml(
        "hosts:\n  far: {kind: agent, url: \"http://10.0.0.5:7070\", key_env: ARCHAIC_DEPLOY_KEY_FAR}\ndeployments: []\n",
    )
    .unwrap();
    let e = build_manager(&file, &|_| None, true).await.err().unwrap();
    assert!(matches!(e, BuildError::MissingKey { .. }));
    assert!(e.to_string().contains("ARCHAIC_DEPLOY_KEY_FAR"), "{e}");
    let e = build_manager(&file, &|_| Some("  ".into()), true)
        .await
        .err()
        .unwrap();
    assert!(matches!(e, BuildError::MissingKey { .. }));
}

#[tokio::test]
async fn dead_agent_host_does_not_stop_the_server() {
    // Port 1 on loopback refuses connections at once.
    let file = DeploymentsFile::from_yaml(&format!(
        "hosts:\n  far: {{kind: agent, url: \"http://127.0.0.1:1\", key_env: ARCHAIC_DEPLOY_KEY_FAR}}\n\
         deployments:\n  - {{name: qwen, service: vllm, image: \"v/v:1\", settings: {{model: {MODEL}, max_model_len: 49152, \
         gpu_memory_utilization: 0.5}}, placement: {{host: far, gpu: 0, port: 8300, bind: 10.0.0.5}}, policy: always_on}}\n"
    ))
    .unwrap();
    let (m, applied) = build_manager(&file, &|_| Some("k".into()), true)
        .await
        .unwrap();
    assert!(applied.is_some());
    let app = router(m, KEY.into());
    let (s, body) = call(&app, "GET", "/v1/deployments", None).await;
    assert_eq!(s, StatusCode::OK);
    let v = j(&body);
    assert_eq!(v[0]["name"], "qwen");
    assert!(v[0]["last_failure"].is_string(), "{body}");
}

#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    let r = rig();
    let req = Request::get("/v1/deployments")
        .header("authorization", format!("bearer {KEY}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        r.app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn resolve_maps_a_host_start_failure_like_start() {
    let r = rig();
    // declared and cold: one that someone stopped is not started by a call
    let file =
        json!({"hosts": {"here": {"kind": "local"}}, "deployments": [dep("qwen", 8300, 0.5)]});
    let file = DeploymentsFile::from_yaml(&file.to_string()).unwrap();
    r.mgr.apply(&file).await.unwrap();
    r.host.set_down(true);
    let need = json!({"service": "vllm", "model": MODEL, "wait_secs": 0});
    let (s, body) = call(&r.app, "POST", "/v1/needs/resolve", Some(need)).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(j(&body)["code"], "host_unreachable");
}

#[tokio::test]
async fn build_manager_labels_containers_with_the_files_fleet() {
    use archaic_deploy_agent::{AgentPolicy, router as agent_router};
    let host = Arc::new(FakeHost::new());
    host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 24000,
        holders: vec![],
    }]);
    let policy = AgentPolicy::new(vec!["v/".into()], vec![std::env::temp_dir()]).unwrap();
    let app = agent_router(host.clone(), "k".into(), policy);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let file = DeploymentsFile::from_yaml(&format!(
        "fleet: f1\nhosts:\n  far: {{kind: agent, url: \"{url}\", key_env: ARCHAIC_DEPLOY_KEY_FAR}}\n\
         deployments:\n  - {{name: qwen, service: vllm, image: \"v/v:1\", settings: {{model: {MODEL}, max_model_len: 49152, \
         gpu_memory_utilization: 0.5}}, placement: {{host: far, gpu: 0, port: 8300, bind: 10.0.0.5}}, policy: always_on}}\n"
    ))
    .unwrap();
    let (_m, applied) = build_manager(&file, &|_| Some("k".into()), true)
        .await
        .unwrap();
    assert!(applied.is_none(), "{applied:?}");
    let started = host.started();
    assert_eq!(started[0].labels["archaic-deploy.fleet"], "f1");
}

#[test]
fn build_hosts_names_the_missing_key_variable() {
    let file = DeploymentsFile::from_yaml(
        "hosts:\n  far: {kind: agent, url: \"http://10.0.0.5:7070\", key_env: ARCHAIC_DEPLOY_KEY_FAR}\ndeployments: []\n",
    )
    .unwrap();
    let e = build_hosts(&file.hosts, &|_| None).err().unwrap();
    assert!(e.to_string().contains("ARCHAIC_DEPLOY_KEY_FAR"), "{e}");
}

#[tokio::test]
async fn no_call_starts_what_someone_stopped() {
    let r = rig();
    let d = Some(dep("qwen", 8300, 0.5));
    call(&r.app, "POST", "/v1/deployments", d).await;
    let (_, body) = call(&r.app, "POST", "/v1/deployments/qwen/stop", None).await;
    assert_eq!(j(&body)["held"], true);
    let need = json!({"service": "vllm", "model": MODEL, "wait_secs": 0});
    let (s, body) = call(&r.app, "POST", "/v1/needs/resolve", Some(need)).await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    let (s, body) = call(&r.app, "POST", "/v1/deployments/qwen/start", None).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(j(&body)["held"], false);
}
