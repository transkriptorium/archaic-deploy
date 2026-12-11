mod support;

use std::sync::Arc;

use archaic_deploy_agent::nvml::{NvmlApi, NvmlGpus};
use archaic_deploy_agent::{router, serve};
use archaic_deploy_core::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use support::FakeHost;
use tower::ServiceExt;

fn app() -> (Router, Arc<FakeHost>) {
    let host = Arc::new(FakeHost::new());
    (router(host.clone(), "k".into()), host)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(k) = key {
        req = req.header("authorization", format!("Bearer {k}"));
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn spec() -> Value {
    json!({"name": "n", "image": "i", "args": [], "env": {}, "labels": {LABEL_DEPLOYMENT: "dep"},
           "publish": null, "gpu": 0, "mounts": []})
}

#[tokio::test]
async fn healthz_needs_no_key() {
    let (app, _) = app();
    assert_eq!(
        call(&app, "GET", "/healthz", None, None).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn missing_key_is_401_and_nothing_started() {
    let (app, host) = app();
    let (s, body) = call(&app, "POST", "/v1/containers", None, Some(spec())).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(body["error"].is_string());
    assert!(host.calls().is_empty());
}

#[tokio::test]
async fn wrong_key_is_401() {
    let (app, host) = app();
    for key in ["x", "kk", ""] {
        assert_eq!(
            call(&app, "GET", "/v1/gpus", Some(key), None).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        call(
            &app,
            "POST",
            "/v1/containers/c-dep/stop",
            Some("nope"),
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert!(host.calls().is_empty());
}

#[tokio::test]
async fn gpus_lists_what_the_source_reports() {
    let (app, host) = app();
    host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 20000,
        holders: vec![],
    }]);
    let (s, body) = call(&app, "GET", "/v1/gpus", Some("k"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body[0]["total_mib"], 24000);
}

#[tokio::test]
async fn start_then_state_then_stop_round_trips() {
    let (app, host) = app();
    let (s, body) = call(&app, "POST", "/v1/containers", Some("k"), Some(spec())).await;
    assert_eq!((s, body["id"].as_str()), (StatusCode::OK, Some("c-dep")));
    let (_, body) = call(&app, "GET", "/v1/containers/c-dep", Some("k"), None).await;
    assert_eq!(body["state"], "Running");
    let (_, list) = call(&app, "GET", "/v1/containers", Some("k"), None).await;
    assert_eq!(list[0]["deployment"], "dep");
    assert_eq!(
        call(&app, "POST", "/v1/containers/c-dep/stop", Some("k"), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (_, body) = call(&app, "GET", "/v1/containers/c-dep", Some("k"), None).await;
    assert_eq!(body["state"], "Missing");
    assert_eq!(host.calls(), ["start n", "stop c-dep"]);
}

#[tokio::test]
async fn logs_tail_query() {
    let (app, host) = app();
    host.set_logs(&["a", "b", "c"]);
    let (_, body) = call(
        &app,
        "GET",
        "/v1/containers/c-dep/logs?tail=2",
        Some("k"),
        None,
    )
    .await;
    assert_eq!(body["lines"], json!(["b", "c"]));
}

#[tokio::test]
async fn bad_container_id_is_400_and_host_untouched() {
    let (app, host) = app();
    let (s, _) = call(
        &app,
        "POST",
        "/v1/containers/bad%20id/stop",
        Some("k"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(host.calls().is_empty());
}

#[tokio::test]
async fn host_down_is_a_clear_error() {
    let (app, host) = app();
    host.set_down(true);
    let (s, body) = call(&app, "GET", "/v1/gpus", Some("k"), None).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert!(body["error"].as_str().unwrap().contains("unreachable"));
}

#[tokio::test]
async fn empty_key_is_refused_by_serve() {
    let bind = BindAddr::new("127.0.0.1".parse().unwrap()).unwrap();
    let e = serve(
        Arc::new(FakeHost::new()),
        String::new(),
        bind,
        Port::try_new(7070).unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn public_and_unspecified_binds_are_refused() {
    assert!(BindAddr::new("8.8.8.8".parse().unwrap()).is_err());
    assert!(BindAddr::new("0.0.0.0".parse().unwrap()).is_err());
}

struct Stub(Result<Vec<GpuInfo>, HostError>);
impl NvmlApi for Stub {
    fn devices(&self) -> Result<Vec<GpuInfo>, HostError> {
        self.0.clone()
    }
}

#[tokio::test]
async fn nvml_source_maps_devices_and_errors() {
    let gpu = GpuInfo {
        index: 1,
        total_mib: 8,
        free_mib: 4,
        holders: vec![],
    };
    assert_eq!(
        NvmlGpus(Stub(Ok(vec![gpu.clone()]))).gpus().await,
        Ok(vec![gpu])
    );
    let err = HostError::Other("NVML cannot load".into());
    assert_eq!(NvmlGpus(Stub(Err(err.clone()))).gpus().await, Err(err));
}
