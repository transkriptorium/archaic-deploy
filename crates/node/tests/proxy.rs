//! `/svc/<deployment>/...` reaches only the loopback port of a Ready deployment
//! this node owns, and only the path and query of the request.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{
    ContainerId, ContainerState, Deployment, ManagedContainer, Timing, container_spec,
};
use archaic_deploy_fleet::{Identity, Limits, NodeConn};
use archaic_deploy_node::{DESIRED_FILE, Desired, NodeState, PolicyHost, RunCfg, run};
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode};
use axum::routing::{any, get};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use support::fake::{FakeClock, FakeHost, SwitchProbe};
use support::{control, paired_state, temp_dir};

const DIGEST: &str = "a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";

fn dep(name: &str, port: u16) -> Deployment {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "service": "kraken",
        "image": format!("reg.test/archaic/deploy-kraken@sha256:{DIGEST}"),
        "settings": {"gpu_memory_mib": 0},
        "placement": {"host": "node1", "gpu": 0, "port": port, "bind": "127.0.0.1", "cpu_only": true},
        "policy": "always_on",
    }))
    .unwrap()
}

fn running(d: &Deployment, fleet: &str) -> ManagedContainer {
    let spec = container_spec(d, Some(fleet)).unwrap();
    ManagedContainer {
        id: ContainerId("c-kraken".into()),
        deployment: d.name.clone(),
        name: spec.name,
        state: ContainerState::Running,
        labels: spec.labels.into_iter().collect(),
        image: spec.image,
        port: Some(d.placement.port.into_inner()),
        port_ip: Some(std::net::Ipv4Addr::LOCALHOST.into()),
        address: None,
    }
}

/// A service that counts the requests it gets.
async fn backend(hits: Arc<AtomicUsize>) -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let h = hits.clone();
    let app = Router::new()
        .route("/slow", get(std::future::pending::<&'static str>))
        .fallback(any(move |req: Request| {
            let h = h.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                let (p, body) = req.into_parts();
                let mut n = 0usize;
                let mut s = body.into_data_stream();
                while let Some(c) = s.next().await {
                    n += c.unwrap().len();
                }
                let seen = serde_json::json!({
                    "uri": p.uri.to_string(),
                    "host": p.headers.get("host").and_then(|v| v.to_str().ok()),
                    "x_secret": p.headers.get("x-secret").is_some(),
                    "te": p.headers.get("te").is_some(),
                    "bytes": n,
                });
                (
                    [("keep-alive", "timeout=5"), ("x-kept", "yes")],
                    seen.to_string(),
                )
            }
        }));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    port
}

struct Rig {
    dir: PathBuf,
    node: tokio::task::JoinHandle<()>,
    conn: NodeConn,
}

/// A paired node that adopts `kraken` on `port`, its container labelled `fleet`.
async fn rig(name: &str, port: u16, fleet: &str, up: bool, tune: impl FnOnce(&mut RunCfg)) -> Rig {
    rig_with(name, port, fleet, up, tune, |_| {}).await
}

/// `edit` changes the container the fake host holds.
async fn rig_with(
    name: &str,
    port: u16,
    fleet: &str,
    up: bool,
    tune: impl FnOnce(&mut RunCfg),
    edit: impl FnOnce(&mut ManagedContainer),
) -> Rig {
    let probe = SwitchProbe::up();
    probe.up.store(up, Ordering::SeqCst);
    rig_probing(name, port, fleet, Arc::new(probe), tune, edit).await
}

async fn rig_probing(
    name: &str,
    port: u16,
    fleet: &str,
    probe: Arc<dyn archaic_deploy_core::Probe>,
    tune: impl FnOnce(&mut RunCfg),
    edit: impl FnOnce(&mut ManagedContainer),
) -> Rig {
    let c = control().await;
    let dir = temp_dir(name);
    let me: Identity = paired_state(&dir, &c);
    let d = dep("kraken", port);
    let desired = Desired {
        plan_id: Some("p0".into()),
        deployments: vec![d.clone()],
    };
    std::fs::write(
        dir.join(DESIRED_FILE),
        serde_json::to_vec(&desired).unwrap(),
    )
    .unwrap();
    let fake = FakeHost::default();
    let mut cont = running(&d, fleet);
    edit(&mut cont);
    fake.add(cont);
    let policy = AgentPolicy::for_node("reg.test", vec![], vec![]).unwrap();
    let host = Arc::new(PolicyHost::new(fake, policy, "fleet-a".into()).unwrap());
    let mut cfg = RunCfg::new(NodeState::load(&dir).unwrap());
    cfg.heartbeat = Duration::from_millis(50);
    cfg.backoff_min = Duration::from_millis(50);
    cfg.tick = Duration::from_millis(20);
    cfg.poll = Duration::from_millis(10);
    cfg.timing = Timing {
        start_timeout_secs: 3,
        restart_delay_secs: 0,
        ..Timing::default()
    };
    tune(&mut cfg);
    let node = tokio::spawn(run(cfg, host, probe, Arc::new(FakeClock::new(1_000))));
    let conn = c.node_conn(&me, &Limits::default()).await;
    Rig { dir, node, conn }
}

async fn ready(r: &Rig) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let res = fetch(r, "/svc/kraken/ping").await;
            if res.0 != StatusCode::SERVICE_UNAVAILABLE {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("kraken never became ready");
}

async fn fetch(r: &Rig, uri: &str) -> (StatusCode, String) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let res = r.conn.send(req).await.unwrap();
    (res.status(), body(res).await)
}

async fn body(res: axum::http::Response<hyper::body::Incoming>) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

fn done(r: Rig) {
    r.node.abort();
    let _ = std::fs::remove_dir_all(r.dir);
}

#[tokio::test]
async fn svc_proxy_streams_a_64_mib_body_to_the_ready_service() {
    let hits = Arc::new(AtomicUsize::new(0));
    let port = backend(hits.clone()).await;
    let r = rig("proxy-big", port, "fleet-a", true, |_| {}).await;
    ready(&r).await;
    let chunks = futures_util::stream::iter(
        (0..64).map(|_| Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![7u8; 1 << 20]))),
    );
    let req = Request::post("/svc/kraken/up?x=1")
        .body(Body::from_stream(chunks))
        .unwrap();
    let res = r.conn.send(req).await.unwrap();
    assert_eq!(res.status(), 200);
    let seen: serde_json::Value = serde_json::from_str(&body(res).await).unwrap();
    assert_eq!(seen["bytes"], 64 << 20);
    assert_eq!(seen["uri"], "/up?x=1");
    done(r);
}

#[tokio::test]
async fn svc_proxy_refuses_a_deployment_that_is_not_ready() {
    let hits = Arc::new(AtomicUsize::new(0));
    let port = backend(hits.clone()).await;
    // Unhealthy: never Ready.
    let r = rig("proxy-down", port, "fleet-a", false, |_| {}).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fetch(&r, "/svc/kraken/x").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    done(r);
    // Ready by health, but the container is another fleet's: not this node's to reach.
    let r = rig("proxy-foreign", port, "fleet-b", true, |_| {}).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fetch(&r, "/svc/kraken/x").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    done(r);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the service was never reached"
    );
}

#[tokio::test]
async fn svc_proxy_cannot_reach_a_port_that_is_not_a_deployment() {
    let hits = Arc::new(AtomicUsize::new(0));
    let port = backend(hits.clone()).await;
    let r = rig("proxy-trick", port, "fleet-a", true, |_| {}).await;
    ready(&r).await;
    let before = hits.load(Ordering::SeqCst);
    for uri in [
        "/svc/other/x",
        "/svc/../x",
        "/svc/%2e%2e/x",
        "/svc/127.0.0.1:1/x",
        "/svc//x",
    ] {
        assert_eq!(fetch(&r, uri).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
    for uri in [
        "/svc/kraken/../x",
        "/svc/kraken/%2e%2e/x",
        "/svc/kraken/a%2Fb",
        "/svc/kraken/a%5Cb",
    ] {
        assert_eq!(fetch(&r, uri).await.0, StatusCode::BAD_REQUEST, "{uri}");
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before,
        "no refused request connected"
    );

    // An absolute URI and a Host header name nowhere: the target stays 127.0.0.1:<port>.
    let req = Request::get("http://evil.test:9/svc/kraken//evil.test/y")
        .header("host", HeaderValue::from_static("evil.test:9"))
        .header("connection", "x-secret")
        .header("x-secret", "1")
        .header("te", "trailers")
        .body(Body::empty())
        .unwrap();
    let res = r.conn.send(req).await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(
        res.headers().get("keep-alive").is_none(),
        "hop header leaked back"
    );
    assert_eq!(res.headers()["x-kept"], "yes");
    let seen: serde_json::Value = serde_json::from_str(&body(res).await).unwrap();
    assert_eq!(seen["uri"], "//evil.test/y");
    assert_eq!(seen["host"], format!("127.0.0.1:{port}"));
    assert_eq!(
        seen["x_secret"], false,
        "a header named by Connection is hop-by-hop"
    );
    assert_eq!(seen["te"], false);
    done(r);
}

#[tokio::test]
async fn svc_proxy_bounds_the_body_and_the_wait() {
    let hits = Arc::new(AtomicUsize::new(0));
    let port = backend(hits.clone()).await;
    let r = rig("proxy-bounds", port, "fleet-a", true, |c| {
        c.svc_timeout = Duration::from_millis(300);
        c.svc_max_body = 1024;
    })
    .await;
    ready(&r).await;
    let req = Request::post("/svc/kraken/up")
        .header("content-length", "2048")
        .body(Body::from(vec![0u8; 2048]))
        .unwrap();
    assert_eq!(
        r.conn.send(req).await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        fetch(&r, "/svc/kraken/slow").await.0,
        StatusCode::GATEWAY_TIMEOUT
    );
    done(r);
}

#[tokio::test]
async fn svc_proxy_reaches_only_the_port_the_owned_container_published() {
    let hits = Arc::new(AtomicUsize::new(0));
    let port = backend(hits.clone()).await;
    // The Manager says `port`, the container publishes another (a loopback port that
    // is not this deployment's): refused, and nothing is connected.
    let r = rig_with(
        "proxy-port",
        port,
        "fleet-a",
        true,
        |_| {},
        |c| c.port = Some(port ^ 1),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fetch(&r, "/svc/kraken/x").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    done(r);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn svc_proxy_refuses_an_adopted_container_published_off_loopback() {
    let hits = Arc::new(AtomicUsize::new(0));
    let port = backend(hits.clone()).await;
    // Adopted, not started: the policy never saw its bind, the proxy checks it.
    let r = rig_with(
        "proxy-ip",
        port,
        "fleet-a",
        true,
        |_| {},
        |c| c.port_ip = Some("10.0.0.5".parse().unwrap()),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fetch(&r, "/svc/kraken/x").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    done(r);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// On a network without a way out nothing is published: the node goes to the container itself, to see whether it is ready and for every call.
#[tokio::test]
async fn a_container_without_a_way_out_is_reached_at_its_own_address() {
    let hits = Arc::new(AtomicUsize::new(0));
    let there = backend(hits.clone()).await;
    let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = nobody.local_addr().unwrap().port();
    drop(nobody);
    let r = rig_probing(
        "proxy-shut",
        port,
        "fleet-a",
        Arc::new(archaic_deploy_agent::HttpProbe::new()),
        |_| {},
        |c| c.address = Some(([127, 0, 0, 1], there).into()),
    )
    .await;
    ready(&r).await;
    let (status, seen) = fetch(&r, "/svc/kraken/run?x=1").await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert!(seen.contains("/run?x=1"), "{seen}");
    done(r);
    assert!(hits.load(Ordering::SeqCst) > 1);
}

/// Another fleet of this machine has a container of the same name and on the same port. A call never sees it.
#[tokio::test]
async fn what_runs_for_another_fleet_is_not_among_ours() {
    let d = dep("kraken", 8300);
    let fake = FakeHost::default();
    fake.add(running(&d, "fleet-b"));
    let ours = async |fleet: &str| {
        archaic_deploy_node::owned::owned_running(&fake, fleet)
            .await
            .unwrap()
            .len()
    };
    assert_eq!((ours("fleet-a").await, ours("fleet-b").await), (0, 1));
}
