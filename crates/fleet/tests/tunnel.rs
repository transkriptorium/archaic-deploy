//! The tunnel over real TLS sockets on 127.0.0.1: the node dials, the control
//! accepts and becomes the HTTP/2 client.

use std::sync::Arc;
use std::time::{Duration, Instant};

use archaic_deploy_core::DeploymentName;
use archaic_deploy_fleet::wire::{
    ApplyEvent, DiskFree, Hardware, Heartbeat, Leases, NodeApply, NodeEvent, Phase, RotateRequest,
};
use archaic_deploy_fleet::{
    ALPN_NODE, Accepted, Fingerprint, HANDSHAKE_TIMEOUT, Identity, Limits, NodeConn, Pins, Served,
    TunnelError, UPGRADE, accept, client_config, dial, pairing_server_config, pinned_server_config,
    serve_node, sse_events,
};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::routing::get;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

fn pins(id: &Identity) -> Pins {
    let p = Pins::new();
    p.set([id.fingerprint()]);
    p
}

struct Ends {
    control: Identity,
    node: Identity,
    listener: TcpListener,
    addr: String,
}

async fn ends() -> Ends {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    Ends {
        control: Identity::generate("archaic-control"),
        node: Identity::generate("node1"),
        listener,
        addr,
    }
}

impl Ends {
    /// The control's half: one TCP accept, the pinned handshake, the tunnel.
    async fn control_accepts(
        &self,
        l: &Limits,
        timeout: Duration,
    ) -> Result<(Fingerprint, NodeConn), TunnelError> {
        let (tcp, _) = self.listener.accept().await.unwrap();
        let Accepted::Node(tls) = accept(
            tcp,
            pinned_server_config(&self.control, pins(&self.node)),
            pairing_server_config(&self.control),
            HANDSHAKE_TIMEOUT,
        )
        .await
        .unwrap() else {
            panic!("not a node connection")
        };
        serve_node(tls, l, timeout).await
    }

    /// A raw TLS connection to the control with the node's key and ALPN.
    async fn raw_node_tls(&self) -> tokio_rustls::client::TlsStream<TcpStream> {
        let tcp = TcpStream::connect(&self.addr).await.unwrap();
        tokio_rustls::TlsConnector::from(client_config(&self.node, pins(&self.control), ALPN_NODE))
            .connect("control.example".try_into().unwrap(), tcp)
            .await
            .unwrap()
    }
}

/// Node and control connected; the node's side is returned unpolled.
async fn tunnel(svc: Router, l: Limits) -> (NodeConn, Served) {
    let e = ends().await;
    let tls = client_config(&e.node, pins(&e.control), ALPN_NODE);
    let (control, node) = tokio::join!(
        e.control_accepts(&l, HANDSHAKE_TIMEOUT),
        dial(&e.addr, tls, svc, &l)
    );
    let (fp, conn) = control.unwrap();
    assert_eq!(
        fp,
        e.node.fingerprint(),
        "the control knows the node by its key"
    );
    (conn, node.unwrap())
}

fn get_req(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

async fn text(res: axum::http::Response<hyper::body::Incoming>) -> (StatusCode, String) {
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn fp(c: char) -> Fingerprint {
    Fingerprint::try_new(format!("sha256:{}", c.to_string().repeat(64))).unwrap()
}

fn rotate(c: char) -> NodeEvent {
    NodeEvent::Rotate {
        node_next_fp: fp(c),
    }
}

#[tokio::test]
async fn control_calls_a_node_route_through_the_upgraded_connection() {
    let svc = Router::new()
        .route("/node/v1/ping", get(|| async { "pong" }))
        .route("/admin/v1/secret", get(|| async { "leaked" }));
    let (conn, served) = tunnel(svc, Limits::default()).await;
    tokio::spawn(served);
    assert_eq!(
        text(conn.send(get_req("/node/v1/ping")).await.unwrap()).await,
        (StatusCode::OK, "pong".into())
    );
    // Only the node API is reachable, whatever else the router holds.
    let (status, _) = text(conn.send(get_req("/admin/v1/secret")).await.unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn hundred_concurrent_requests_share_one_connection() {
    // Every handler waits for all hundred, so they must be in flight at once.
    let barrier = Arc::new(tokio::sync::Barrier::new(100));
    let svc = Router::new().route(
        "/node/v1/ping",
        get(move || {
            let b = barrier.clone();
            async move {
                b.wait().await;
                "pong"
            }
        }),
    );
    let (conn, served) = tunnel(svc, Limits::default()).await;
    tokio::spawn(served);
    let calls = (0..100).map(|_| {
        let c = conn.clone();
        async move { c.send(get_req("/node/v1/ping")).await.unwrap().status() }
    });
    let statuses = tokio::time::timeout(
        Duration::from_secs(10),
        futures_util::future::join_all(calls),
    )
    .await
    .expect("requests were serialised, not multiplexed");
    assert!(statuses.iter().all(|s| *s == StatusCode::OK));
}

fn events_route(events: Vec<NodeEvent>) -> Router {
    Router::new().route(
        "/node/v1/events",
        get(move || {
            let events = events.clone();
            async move {
                let s = futures_util::stream::iter(events)
                    .map(|e| Ok::<Event, std::convert::Infallible>(e.sse()));
                Sse::new(s)
            }
        }),
    )
}

#[tokio::test]
async fn sse_stream_delivers_events_in_order() {
    let sent: Vec<NodeEvent> = ['a', 'b', 'c', 'd'].into_iter().map(rotate).collect();
    let (conn, served) = tunnel(events_route(sent.clone()), Limits::default()).await;
    tokio::spawn(served);
    let res = conn.send(get_req("/node/v1/events")).await.unwrap();
    let got: Vec<_> = sse_events(res.into_body(), 1 << 20)
        .map(|e| serde_json::to_value(e.unwrap()).unwrap())
        .collect()
        .await;
    let sent: Vec<_> = sent
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect();
    assert_eq!(got, sent);
}

#[tokio::test]
async fn an_event_over_max_event_bytes_ends_the_stream() {
    let big = NodeEvent::Heartbeat(Heartbeat {
        hardware: Hardware {
            disks: (0..100)
                .map(|i| DiskFree {
                    root: format!("/srv/data/{i}"),
                    free_mib: 1,
                })
                .collect(),
            ..hardware()
        },
        ..heartbeat()
    });
    let events = vec![rotate('a'), big, rotate('b')];
    let (conn, served) = tunnel(events_route(events), Limits::default()).await;
    tokio::spawn(served);
    let res = conn.send(get_req("/node/v1/events")).await.unwrap();
    let mut s = Box::pin(sse_events(res.into_body(), 1024));
    assert!(matches!(s.next().await, Some(Ok(NodeEvent::Rotate { .. }))));
    let e = s.next().await;
    assert!(
        matches!(e, Some(Err(TunnelError::EventTooLarge(1024)))),
        "{e:?}"
    );
    assert!(
        s.next().await.is_none(),
        "the stream goes on past an oversize event"
    );
}

#[tokio::test]
async fn a_plain_get_without_upgrade_gets_426() {
    let e = ends().await;
    let l = Limits::default();
    let (control, client) =
        tokio::join!(e.control_accepts(&l, Duration::from_millis(500)), async {
            let (mut send, conn) =
                hyper::client::conn::http1::handshake(TokioIo::new(e.raw_node_tls().await))
                    .await
                    .unwrap();
            tokio::spawn(conn);
            let mut seen = vec![];
            for (method, path) in [
                ("GET", "/node/v1/connect"),
                ("POST", "/node/v1/connect"),
                ("GET", "/admin/v1/nodes"),
                ("GET", "/node/v1/pair"),
            ] {
                let req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("host", "control.example")
                    .body(Body::empty())
                    .unwrap();
                let res = send.send_request(req).await.unwrap();
                seen.push((
                    res.status(),
                    res.headers()
                        .get("upgrade")
                        .map(|v| v.to_str().unwrap().to_string()),
                ));
            }
            seen
        });
    assert_eq!(
        client,
        vec![
            (StatusCode::UPGRADE_REQUIRED, Some(UPGRADE.to_string())),
            (StatusCode::FORBIDDEN, None),
            (StatusCode::FORBIDDEN, None),
            (StatusCode::FORBIDDEN, None),
        ]
    );
    // The client hung up without an upgrade: no tunnel.
    assert!(
        matches!(control, Err(TunnelError::NoUpgrade)),
        "{control:?}"
    );
}

#[tokio::test]
async fn a_slow_client_is_dropped_before_any_tunnel() {
    let e = ends().await;
    let t = Instant::now();
    let l = Limits::default();
    let (control, _client) =
        tokio::join!(e.control_accepts(&l, Duration::from_millis(300)), async {
            let mut tls = e.raw_node_tls().await;
            tls.write_all(b"GET /node/v1/connect HTTP/1.1\r\nHost: c")
                .await
                .unwrap();
            tls.flush().await.unwrap();
            tls
        });
    assert!(
        matches!(control, Err(TunnelError::TimedOut(_))),
        "{control:?}"
    );
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_pinned_connection_without_the_node_alpn_gets_no_tunnel() {
    let e = ends().await;
    let (server, _client) = tokio::join!(
        async {
            let (tcp, _) = e.listener.accept().await.unwrap();
            accept(
                tcp,
                pinned_server_config(&e.control, pins(&e.node)),
                pairing_server_config(&e.control),
                HANDSHAKE_TIMEOUT,
            )
            .await
        },
        async {
            let tcp = TcpStream::connect(&e.addr).await.unwrap();
            // The node's key, but no ALPN at all.
            let mut c = (*client_config(&e.node, pins(&e.control), ALPN_NODE)).clone();
            c.alpn_protocols.clear();
            tokio_rustls::TlsConnector::from(Arc::new(c))
                .connect("control.example".try_into().unwrap(), tcp)
                .await
                .unwrap()
        }
    );
    let Ok(Accepted::Node(tls)) = server else {
        panic!("{server:?}")
    };
    let r = serve_node(tls, &Limits::default(), HANDSHAKE_TIMEOUT).await;
    assert!(matches!(r, Err(TunnelError::NotNodeAlpn)), "{r:?}");
}

#[tokio::test]
async fn dead_peer_is_noticed_within_ping_timeout() {
    let l = Limits {
        ping_every: Duration::from_millis(100),
        ping_timeout: Duration::from_millis(200),
        ..Limits::default()
    };
    // The node's side is never polled: the socket stays open, nothing answers.
    let (conn, _silent_node) = tunnel(Router::new(), l).await;
    let t = Instant::now();
    let why = tokio::time::timeout(Duration::from_secs(3), conn.closed())
        .await
        .expect("a silent peer was never noticed");
    assert!(why.contains("this side closed it"), "{why}");
    assert!(
        t.elapsed() < Duration::from_millis(1500),
        "{:?}",
        t.elapsed()
    );
    assert!(conn.send(get_req("/node/v1/ping")).await.is_err());
}

fn hardware() -> Hardware {
    Hardware {
        gpus: vec![
            serde_json::from_value(serde_json::json!({
                "index": 0, "total_mib": 49152, "free_mib": 30000, "holders": []
            }))
            .unwrap(),
        ],
        cpu_cores: 32,
        ram_total_mib: 128_000,
        ram_free_mib: 64_000,
        disks: vec![DiskFree {
            root: "/srv/models".into(),
            free_mib: 900_000,
        }],
    }
}

fn heartbeat() -> Heartbeat {
    Heartbeat {
        seq: 7,
        at: 1_766_000_000,
        hardware: hardware(),
        containers: vec![
            serde_json::from_value(serde_json::json!({
                "id": "abc123", "deployment": "layout", "name": "archaic-layout",
                "state": "Running", "labels": {}, "image": "registry.example/archaic/deploy-layout@sha256:0", "port": 8301
            }))
            .unwrap(),
        ],
        statuses: vec![
            serde_json::from_value(serde_json::json!({
                "name": "layout", "service": "layout", "state": "ready", "url": "http://127.0.0.1:8301/",
                "started_at": 1, "last_failure": null, "gpu_memory_mib": 3000, "last_used": null,
                "restarts": 0, "host": "node1", "leases": 0
            }))
            .unwrap(),
        ],
        desired_plan: Some("plan-1".into()),
        key_age_days: 3,
        draining: vec![],
        update: None,
    }
}

/// Every wire body: JSON out, JSON in, the same JSON out again.
fn round_trips<T: serde::Serialize + serde::de::DeserializeOwned>(v: &T) -> serde_json::Value {
    let json = serde_json::to_value(v).unwrap();
    let back: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(back).unwrap(), json);
    json
}

/// The same JSON with one extra field must be refused.
fn refuses_unknown<T: serde::de::DeserializeOwned>(mut json: serde_json::Value) {
    json.as_object_mut()
        .unwrap()
        .insert("surprise".into(), true.into());
    assert!(
        serde_json::from_value::<T>(json.clone()).is_err(),
        "unknown field accepted: {json}"
    );
}

#[test]
fn wire_bodies_round_trip_json() {
    let step = serde_json::json!({
        "name": "layout", "host": "node1", "action": "create",
        "outcome": "Started"
    });
    let item = serde_json::json!({
        "name": "layout", "action": "create", "host": "node1", "from": null,
        "to": {"host": "node1", "gpu": 0, "port": 8301, "bind": "127.0.0.1"},
        "container": null, "leases": null, "reason": "new"
    });
    let deployment = serde_json::json!({
        "name": "layout", "service": "layout",
        "image": "registry.example/archaic/deploy-layout@sha256:a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60",
        "settings": {"gpu_memory_mib": 3000}, "placement": {"host": "node1", "gpu": 0, "port": 8301, "bind": "127.0.0.1"},
        "policy": "always_on"
    });

    let hb = round_trips(&heartbeat());
    refuses_unknown::<Heartbeat>(hb.clone());
    refuses_unknown::<Hardware>(hb["hardware"].clone());
    refuses_unknown::<DiskFree>(hb["hardware"]["disks"][0].clone());

    let apply = NodeApply {
        plan_id: "plan-1".into(),
        plan_hash: "f".repeat(64),
        actor: "admin".into(),
        phase: Phase::Start,
        items: vec![serde_json::from_value(item).unwrap()],
        deployments: vec![serde_json::from_value(deployment).unwrap()],
        allow_moves: false,
        force_leases: true,
        proceed_without: Default::default(),
    };
    let json = round_trips(&apply);
    assert_eq!(json["phase"], "start");
    refuses_unknown::<NodeApply>(json.clone());
    let mut with_fleet = json;
    with_fleet["fleet"] = "other".into();
    assert!(serde_json::from_value::<NodeApply>(with_fleet).is_err());

    let ev = ApplyEvent {
        plan_id: "plan-1".into(),
        phase: Phase::Stop,
        step: serde_json::from_value(step).unwrap(),
        at: 5,
    };
    refuses_unknown::<ApplyEvent>(round_trips(&ev));

    let leases = round_trips(&Leases(
        [(DeploymentName::try_new("layout").unwrap(), 2)].into(),
    ));
    assert_eq!(leases, serde_json::json!({"layout": 2}));

    let rot = RotateRequest {
        rotate_node: true,
        control_next_fp: Some(fp('e')),
        node_next_fp: Some(fp('f')),
    };
    refuses_unknown::<RotateRequest>(round_trips(&rot));

    for e in [
        NodeEvent::Heartbeat(heartbeat()),
        NodeEvent::Apply(ev),
        rotate('a'),
    ] {
        let json = round_trips(&e);
        assert_eq!(json["event"], e.name());
        let mut extra = json.clone();
        extra["data"]
            .as_object_mut()
            .unwrap()
            .insert("surprise".into(), true.into());
        assert!(
            serde_json::from_value::<NodeEvent>(extra).is_err(),
            "{}",
            e.name()
        );
    }
    assert_eq!(rotate('a').name(), "rotate");
    assert!(
        serde_json::from_value::<NodeEvent>(serde_json::json!({"event": "other", "data": {}}))
            .is_err()
    );
}

#[tokio::test]
async fn a_node_that_answers_pings_but_not_requests_times_out() {
    let svc = Router::new().route("/node/v1/hang", get(std::future::pending::<&'static str>));
    let (conn, served) = tunnel(svc, Limits::default()).await;
    tokio::spawn(served); // polled, so pings are answered
    let t = Instant::now();
    let err = conn
        .send_within(get_req("/node/v1/hang"), Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(matches!(err, TunnelError::TimedOut(_)), "{err:?}");
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_path_cannot_climb_out_of_the_node_api() {
    let svc = Router::new()
        .route("/node/v1/ping", get(|| async { "pong" }))
        .route("/admin/v1/secret", get(|| async { "leaked" }))
        .route("/secret", get(|| async { "leaked" }));
    let (conn, served) = tunnel(svc, Limits::default()).await;
    tokio::spawn(served);
    for path in [
        "/node/v1/../admin/v1/secret",
        "/node/v1/%2e%2e/admin/v1/secret",
        "/node/v1/%2E%2E/secret",
        "/node/v1/..%2fadmin/v1/secret",
        "/svc/../admin/v1/secret",
        "/svc/%2e%2e/%2e%2e/secret",
        "/node/v1/./../secret",
        "//admin/v1/secret",
        "/admin/v1/secret",
        "/node/v1",
    ] {
        let (status, body) = text(conn.send(get_req(path)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_ne!(body, "leaked", "{path}");
    }
}

/// A control that does not know the key, as after an unpairing, is told from one that is not there: the node's log says so.
#[tokio::test]
async fn a_node_can_tell_that_it_was_turned_away() {
    let e = ends().await;
    let other = Identity::generate("other");
    let server = async {
        let (tcp, _) = e.listener.accept().await.unwrap();
        accept(
            tcp,
            pinned_server_config(&e.control, pins(&other)),
            pairing_server_config(&e.control),
            HANDSHAKE_TIMEOUT,
        )
        .await
        .is_ok()
    };
    let tls = client_config(&e.node, pins(&e.control), ALPN_NODE);
    let limits = Limits::default();
    let dialed = dial(&e.addr, tls.clone(), Router::new(), &limits);
    let (_, r) = tokio::join!(server, dialed);
    let why = r.err().expect("no tunnel");
    assert!(why.turned_away(), "{why:?}");
    drop(e.listener);
    let why = dial(&e.addr, tls, Router::new(), &limits).await;
    let why = why.err().expect("nobody is there");
    assert!(!why.turned_away(), "{why:?}");
}

/// The node's program is gone: whoever calls is told that the tunnel ended, and not only that there was an error.
#[tokio::test]
async fn a_call_over_a_tunnel_that_ended_says_so() {
    let (conn, node) = tunnel(Router::new(), Limits::default()).await;
    let node = tokio::spawn(node);
    let ask = || conn.send(Request::get("/svc/a/b").body(Body::empty()).unwrap());
    assert!(ask().await.is_ok());
    node.abort();
    let _ = node.await;
    let e = ask().await.unwrap_err();
    assert!(
        matches!(&e, TunnelError::Ended(why) if !why.is_empty()),
        "{e:?}"
    );
    assert!(!e.to_string().contains("this side"), "{e}");
}

#[test]
fn the_update_bodies_round_trip_and_refuse_unknown_fields() {
    use archaic_deploy_fleet::wire::{UpdateCommand, UpdateReport};
    let report = serde_json::json!({
        "off": null,
        "now": {"image": "reg.test/archaic/deploy-node@sha256:a", "step": "handing_over"},
        "last": {"image": "reg.test/archaic/deploy-node@sha256:b", "ok": false, "reason": "it ended", "transient": true, "at": 5}
    });
    let r: UpdateReport = serde_json::from_value(report.clone()).unwrap();
    assert_eq!(round_trips(&r), report);
    refuses_unknown::<UpdateReport>(report);
    // a command without the two optional flags is as with both off
    let c: UpdateCommand =
        serde_json::from_value(serde_json::json!({"image": "x", "version": null})).unwrap();
    assert!(!c.allow_older && !c.retry);
    refuses_unknown::<UpdateCommand>(round_trips(&c));
    // a heartbeat without the field is as it was before it existed
    let mut hb = round_trips(&heartbeat());
    assert!(hb.get("update").is_none());
    hb.as_object_mut()
        .unwrap()
        .insert("update".into(), serde_json::to_value(&r).unwrap());
    assert!(
        serde_json::from_value::<Heartbeat>(hb)
            .unwrap()
            .update
            .is_some()
    );
}
