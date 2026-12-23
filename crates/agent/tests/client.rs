mod support;

use std::sync::Arc;

use archaic_deploy_agent::{AgentClient, AgentPolicy, HttpProbe, router};
use archaic_deploy_core::*;
use axum::{Router, routing::get};
use support::FakeHost;
use url::Url;

async fn spawn(app: Router) -> Url {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", l.local_addr().unwrap())).unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

fn spec(image: &str) -> ContainerSpec {
    serde_json::from_value(serde_json::json!({
        "name": "archaic-deploy-dep", "image": image, "args": [], "env": {},
        "labels": {LABEL_DEPLOYMENT: "dep"}, "publish": null, "gpu": 0, "mounts": []
    }))
    .unwrap()
}

async fn agent(host: Arc<FakeHost>) -> Url {
    let root = std::env::temp_dir();
    let policy = AgentPolicy::new(vec!["registry.example/".into()], vec![root]).unwrap();
    spawn(router(host, "k".into(), policy)).await
}

#[tokio::test]
async fn client_round_trips_against_the_real_router() {
    let host = Arc::new(FakeHost::new());
    host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 20000,
        holders: vec![],
    }]);
    host.set_logs(&["a", "b", "c"]);
    let c = AgentClient::new(agent(host.clone()).await, "k".into());

    assert_eq!(c.gpus().await.unwrap()[0].free_mib, 20000);
    let id = c.start(&spec("registry.example/vllm:1")).await.unwrap();
    assert_eq!(c.state(&id).await.unwrap(), ContainerState::Running);
    let list = c.list_managed().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, id);
    assert_eq!(list[0].image, "registry.example/vllm:1");
    assert_eq!(list[0].labels[LABEL_DEPLOYMENT], "dep");
    assert_eq!(c.logs(&id, 2).await.unwrap(), vec!["b", "c"]);
    c.stop(&id).await.unwrap();
    assert_eq!(c.state(&id).await.unwrap(), ContainerState::Missing);
}

#[tokio::test]
async fn client_with_wrong_key_gets_refused() {
    let url = agent(Arc::new(FakeHost::new())).await;
    let e = AgentClient::new(url, "wrong".into())
        .gpus()
        .await
        .unwrap_err();
    assert!(
        matches!(&e, HostError::Refused(m) if m.contains("wrong bearer key")),
        "{e}"
    );
}

#[tokio::test]
async fn policy_refusal_names_the_reason() {
    let url = agent(Arc::new(FakeHost::new())).await;
    let e = AgentClient::new(url, "k".into())
        .start(&spec("evil.example/x"))
        .await
        .unwrap_err();
    assert!(
        matches!(&e, HostError::Refused(m) if m.contains("agent policy") && m.contains("not allowed")),
        "{e}"
    );
}

#[tokio::test]
async fn unreachable_agent_is_unreachable() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}", l.local_addr().unwrap())).unwrap();
    drop(l);
    let e = AgentClient::new(url, "k".into()).gpus().await.unwrap_err();
    assert!(matches!(e, HostError::Unreachable(_)), "{e}");
}

#[tokio::test]
async fn probe_reads_vllm_health_and_models() {
    let app = Router::new().route("/health", get(|| async { "" })).route(
        "/v1/models",
        get(|| async {
            axum::Json(serde_json::json!({"data": [{"id": "m", "max_model_len": 8192}]}))
        }),
    );
    let o = HttpProbe::new()
        .probe(&spawn(app).await, ServiceKind::Vllm)
        .await;
    assert_eq!(
        o.health,
        Some(HealthReport {
            ok: true,
            model: None
        })
    );
    assert_eq!(
        o.models,
        Some(vec![ModelEntry {
            id: "m".into(),
            max_model_len: Some(8192)
        }])
    );
}

#[tokio::test]
async fn probe_reads_pero_health_json() {
    let app = Router::new().route(
        "/health",
        get(|| async { axum::Json(serde_json::json!({"ok": true, "pages": 3})) }),
    );
    let o = HttpProbe::new()
        .probe(&spawn(app).await, ServiceKind::Pero)
        .await;
    assert_eq!(
        o.health,
        Some(HealthReport {
            ok: true,
            model: None
        })
    );
    assert_eq!(o.models, None);
}

#[tokio::test]
async fn probe_models_404_is_none() {
    let app = Router::new().route("/health", get(|| async { "" }));
    let o = HttpProbe::new()
        .probe(&spawn(app).await, ServiceKind::Vllm)
        .await;
    assert!(o.health.is_some());
    assert_eq!(o.models, None);
}

#[tokio::test]
async fn probe_unreachable_is_all_none() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}", l.local_addr().unwrap())).unwrap();
    drop(l);
    assert_eq!(
        HttpProbe::new().probe(&url, ServiceKind::Vllm).await,
        Observed::default()
    );
}

#[tokio::test]
async fn stop_of_a_gone_container_is_ok() {
    let url = agent(Arc::new(FakeHost::new())).await;
    let c = AgentClient::new(url, "k".into());
    c.stop(&ContainerId("gone".into())).await.unwrap();
}

#[tokio::test]
async fn agent_502_is_unreachable_and_409_refused() {
    use axum::http::StatusCode;
    let body = |s: StatusCode| async move { (s, axum::Json(serde_json::json!({"error": "boom"}))) };
    let app = Router::new()
        .route("/v1/gpus", get(move || body(StatusCode::BAD_GATEWAY)))
        .route("/v1/containers", get(move || body(StatusCode::CONFLICT)));
    let c = AgentClient::new(spawn(app).await, "k".into());
    assert!(matches!(c.gpus().await, Err(HostError::Unreachable(_))));
    assert!(matches!(c.list_managed().await, Err(HostError::Refused(_))));
}

#[tokio::test]
async fn a_404_without_the_agents_code_is_not_missing() {
    // An empty router answers a bare 404, as a wrong base URL or a proxy would.
    let c = AgentClient::new(spawn(Router::new()).await, "k".into());
    let e = c.state(&ContainerId("x".into())).await.unwrap_err();
    assert!(matches!(e, HostError::Other(_)), "{e}");
}

#[test]
fn debug_never_shows_the_key() {
    let c = AgentClient::new(Url::parse("http://h:1").unwrap(), "s3cret".into());
    assert!(!format!("{c:?}").contains("s3cret"));
}

/// The digits at the end of the name make it longer than an agent of 0.5.0 takes: that is known before anything stops.
#[tokio::test]
async fn an_old_agent_is_asked_before_a_long_name_is_sent() {
    let long = |n: usize| {
        let mut s = spec("registry.example/vllm:1");
        s.name = format!("archaic-deploy-{}-0123abcd", "a".repeat(n));
        s.labels.insert(LABEL_DEPLOYMENT.into(), "a".repeat(n));
        s
    };
    let host = Arc::new(FakeHost::new());
    let new = AgentClient::new(agent(host.clone()).await, "k".into());
    new.takes(&long(63)).await.unwrap();
    // it says what its policy and its machine refuse, and starts nothing for it
    let e = new.takes(&spec("evil.example/x")).await.unwrap_err();
    assert!(e.to_string().contains("not allowed"), "{e}");
    let e = new
        .takes(&spec("registry.example/absent:1"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("not on the machine"), "{e}");
    assert!(host.list_managed().await.unwrap().is_empty());
    // one of before: the same answers, and no word about its version
    let old = Router::new().route(
        "/v1/containers",
        get(|| async { axum::Json(serde_json::json!([])) }),
    );
    let old = AgentClient::new(spawn(old).await, "k".into());
    assert!(old.takes(&long(54)).await.is_ok());
    let e = old.takes(&long(55)).await.unwrap_err();
    assert!(e.to_string().contains("update the agent"), "{e}");
}
