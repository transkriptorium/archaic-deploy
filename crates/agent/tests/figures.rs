//! The figures: who may ask, what a read-only agent refuses, and what two readings say.
use std::sync::{Arc, Mutex};

use archaic_deploy_agent::nvml::{CardReading, ReadCards};
use archaic_deploy_agent::{AgentClient, Sampler, read_only_router};
use archaic_deploy_core::*;
use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use tower::ServiceExt;

/// One model server on a card and one container that is on none; the processor time grows with each reading.
#[derive(Default)]
struct Two(Mutex<u64>);

#[async_trait]
impl ReadContainers for Two {
    async fn readings(&self, pids: bool) -> Result<Vec<ContainerReading>, HostError> {
        let mut n = self.0.lock().unwrap();
        *n += 1;
        let one = |id: &str, ports: Vec<u16>, own: u64, pid: u32| ContainerReading {
            id: id.into(),
            figures: ContainerFigures {
                name: id.into(),
                ports,
                ram_mib: Some(512),
                ..Default::default()
            },
            cpu: Some((*n * own, *n * 1_000)),
            pids: pids.then(|| vec![pid]),
        };
        Ok(vec![
            one("model", vec![8001], 250, 40),
            one("front", vec![8002], 10, 41),
        ])
    }
}

struct OneCard;

impl ReadCards for OneCard {
    fn cards(&self) -> Result<Vec<CardReading>, HostError> {
        let card = CardFigures {
            name: Some("Card X".into()),
            total_mib: Some(24_000),
            ..Default::default()
        };
        Ok(vec![(card, vec![(40, Some(9_000)), (77, Some(1))])])
    }
}

struct Broken;

#[async_trait]
impl ReadContainers for Broken {
    async fn readings(&self, _: bool) -> Result<Vec<ContainerReading>, HostError> {
        Err(HostError::Unreachable("no daemon".into()))
    }
}

impl ReadCards for Broken {
    fn cards(&self) -> Result<Vec<CardReading>, HostError> {
        Err(HostError::Other("driver mismatch".into()))
    }
}

async fn status(app: &Router, method: &str, uri: &str, key: &str) -> StatusCode {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {key}"))
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn two_readings_say_what_each_container_uses() {
    let s = Sampler::new(vec!["/".into()])
        .with_containers(Arc::new(Two::default()))
        .with_cards(Arc::new(OneCard));
    assert!(s.latest().is_none());
    s.sample().await;
    let first = s.latest().unwrap().containers.unwrap();
    assert!(
        first.iter().all(|c| c.cpu_percent.is_none()),
        "one reading says no use, and not 0"
    );
    s.sample().await;
    let f = s.latest().unwrap();
    let all = f.containers.unwrap();
    let of = |n: &str| all.iter().find(|c| c.name == n).unwrap();
    assert_eq!(
        (of("model").cpu_percent, of("model").card_mib),
        (Some(25.0), Some(9_000))
    );
    assert_eq!(
        (of("front").cpu_percent, of("front").card_mib),
        (Some(1.0), Some(0))
    );
    assert_eq!(f.cards.unwrap()[0].name.as_deref(), Some("Card X"));
    // the machine this test runs on
    assert!(f.ram_total_mib.unwrap() > 0 && f.cpu_cores.unwrap() > 0);
    assert!(f.at > 0 && f.disks[0].total_mib >= f.disks[0].free_mib);
}

#[tokio::test]
async fn what_can_not_be_read_is_not_known() {
    let s = Sampler::new(vec!["/nonexistent/no/mount".into()])
        .with_containers(Arc::new(Broken))
        .with_cards(Arc::new(Broken));
    s.sample().await;
    let f = s.latest().unwrap();
    assert_eq!((f.cards, f.containers), (None, None));
}

#[tokio::test]
async fn a_read_only_agent_tells_figures_and_nothing_else() {
    let s = Arc::new(Sampler::new(vec![]).with_containers(Arc::new(Two::default())));
    let app = read_only_router(s.clone(), "k".into());
    let get = |key| status(&app, "GET", "/v1/figures", key);
    assert_eq!(get("k").await, StatusCode::SERVICE_UNAVAILABLE);
    s.sample().await;
    assert_eq!(get("k").await, StatusCode::OK);
    assert_eq!(get("wrong").await, StatusCode::UNAUTHORIZED);
    for (method, uri) in [
        ("GET", "/v1/containers"),
        ("POST", "/v1/containers"),
        ("GET", "/v1/containers/abc"),
        ("POST", "/v1/containers/abc/stop"),
        ("GET", "/v1/containers/abc/logs"),
        ("GET", "/v1/gpus"),
    ] {
        assert_eq!(
            status(&app, method, uri, "k").await,
            StatusCode::NOT_FOUND,
            "{method} {uri}"
        );
    }
    for method in ["POST", "PUT", "DELETE"] {
        let s = status(&app, method, "/v1/figures", "k").await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{method}");
    }
}

#[tokio::test]
async fn the_client_reads_the_figures_and_an_older_agent_refuses_them() {
    let s = Arc::new(Sampler::new(vec![]).with_containers(Arc::new(Two::default())));
    s.sample().await;
    let serve = |app: Router| async {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        tokio::spawn(async { axum::serve(l, app).await.unwrap() });
        AgentClient::new(url.parse().unwrap(), "k".into())
    };
    let new = serve(read_only_router(s.clone(), "k".into())).await;
    assert_eq!(new.figures().await.unwrap(), s.latest().unwrap());
    let old = serve(Router::new()).await;
    assert!(matches!(old.figures().await, Err(HostError::Other(_))));
}

#[test]
fn either_side_may_be_newer() {
    let newer = r#"{"at": 5, "os": "X 1", "fans": 3, "cards": [{"index": 0, "watts": 200}]}"#;
    let f: Figures = serde_json::from_str(newer).unwrap();
    assert_eq!((f.at, f.os.as_deref()), (5, Some("X 1")));
    assert_eq!((f.ram_total_mib, f.containers), (None, None));
    assert_eq!(
        serde_json::from_str::<Figures>("{}").unwrap(),
        Figures::default()
    );
}
