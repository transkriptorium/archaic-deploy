mod support;

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use archaic_deploy_fleet::wire::NodeEvent;
use archaic_deploy_fleet::{
    Accepted, Fingerprint, HANDSHAKE_TIMEOUT, Identity, Limits, NodeConn, Pins, accept,
    pairing_server_config, pinned_server_config, serve_node, sse_events,
};
use archaic_deploy_node::{ControlPin, NodeState, RunCfg, run};
use axum::body::Body;
use axum::http::Request;
use futures_util::StreamExt;
use serde_json::{Value, json};
use support::{FixedClock, control, paired_state, policy_host, temp_dir};
use tokio::net::TcpListener;

fn cfg(dir: &std::path::Path) -> RunCfg {
    let mut c = RunCfg::new(NodeState::load(dir).unwrap());
    c.heartbeat = Duration::from_millis(100);
    c.backoff_min = Duration::from_millis(50);
    c.backoff_max = Duration::from_millis(200);
    c
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn start(dir: &std::path::Path, clock: u64) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run(
        cfg(dir),
        policy_host(),
        Arc::new(support::fake::SwitchProbe::up()),
        Arc::new(FixedClock(clock)),
    ))
}

/// One node connection as a control whose key is `me`, accepting only `nodes`.
/// Err when either side refused the other's key.
async fn accept_as(
    l: &TcpListener,
    me: &Identity,
    nodes: &[&Fingerprint],
) -> Result<(Fingerprint, NodeConn), String> {
    let (tcp, _) = tokio::time::timeout(Duration::from_secs(5), l.accept())
        .await
        .expect("the node dials")
        .unwrap();
    let pins = Pins::new();
    pins.set(nodes.iter().map(|f| (*f).clone()));
    match accept(
        tcp,
        pinned_server_config(me, pins),
        pairing_server_config(me),
        HANDSHAKE_TIMEOUT,
    )
    .await
    {
        Ok(Accepted::Node(tls)) => serve_node(tls, &Limits::default(), HANDSHAKE_TIMEOUT)
            .await
            .map_err(|e| e.to_string()),
        Ok(_) => Err("not a node connection".into()),
        Err(e) => Err(e.to_string()),
    }
}

async fn post_rotate(conn: &NodeConn, body: Value) -> u16 {
    let req = Request::post("/node/v1/rotate")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    conn.send(req).await.unwrap().status().as_u16()
}

fn ack(fp: &Fingerprint) -> Value {
    json!({ "rotate_node": false, "node_next_fp": fp })
}

/// The first `rotate` event on a fresh events stream.
async fn announced(conn: &NodeConn) -> Fingerprint {
    let res = conn
        .send(Request::get("/node/v1/events").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let mut evs = Box::pin(sse_events(res.into_body(), 1 << 20));
    let find = async {
        while let Some(ev) = evs.next().await {
            if let NodeEvent::Rotate { node_next_fp } = ev.unwrap() {
                return node_next_fp;
            }
        }
        panic!("events ended")
    };
    tokio::time::timeout(Duration::from_secs(5), find)
        .await
        .expect("a rotate event")
}

async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..100 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

fn key_fp(dir: &std::path::Path, stem: &str) -> Option<Fingerprint> {
    Identity::load(dir, stem).ok().map(|i| i.fingerprint())
}

fn pin(dir: &std::path::Path) -> ControlPin {
    serde_json::from_slice(&std::fs::read(dir.join("control.json")).unwrap()).unwrap()
}

/// Acknowledges `next`, then expects the node back on it, and the old key gone.
async fn finish(
    c: &support::Control,
    dir: &std::path::Path,
    conn: &NodeConn,
    old: &Fingerprint,
    next: &Fingerprint,
) {
    assert_eq!(post_rotate(conn, ack(next)).await, 204);
    let (fp, _conn) = accept_as(&c.listener, &c.id, &[old, next]).await.unwrap();
    assert_eq!(&fp, next, "the node reconnects on its new key");
    until("node.key is the new key", || {
        key_fp(dir, "node").as_ref() == Some(next)
    })
    .await;
    assert!(!dir.join("next.key").exists() && !dir.join("next.crt").exists());
    let mode = std::fs::metadata(dir.join("node.key"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn node_rotation_switches_keys_after_a_successful_reconnect() {
    let c = control().await;
    let dir = temp_dir("rotate-node");
    let old = paired_state(&dir, &c).fingerprint();
    let node = start(&dir, 1);

    // `archaic-deploy-node rotate`: a new key beside the old one, 0600.
    let next = archaic_deploy_node::rotate(&dir).unwrap();
    assert_ne!(next, old);
    let mode = std::fs::metadata(dir.join("next.key"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(
        archaic_deploy_node::rotate(&dir).unwrap(),
        next,
        "one pending key"
    );

    let (fp, conn) = accept_as(&c.listener, &c.id, &[&old]).await.unwrap();
    assert_eq!(fp, old);
    assert_eq!(announced(&conn).await, next);
    // An acknowledgement for a key the node did not announce changes nothing.
    assert_eq!(post_rotate(&conn, ack(&old)).await, 409);
    finish(&c, &dir, &conn, &old, &next).await;

    // No way back: the next dial is on the new key, which the old pin set refuses.
    assert!(accept_as(&c.listener, &c.id, &[&old]).await.is_err());
    let (fp, _conn) = accept_as(&c.listener, &c.id, &[&next]).await.unwrap();
    assert_eq!(fp, next);
    node.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_new_key_the_control_refuses_leaves_the_old_one_working() {
    let c = control().await;
    let dir = temp_dir("rotate-refused");
    let old = paired_state(&dir, &c).fingerprint();
    let node = start(&dir, 1);
    let next = archaic_deploy_node::rotate(&dir).unwrap();

    let (_, conn) = accept_as(&c.listener, &c.id, &[&old]).await.unwrap();
    assert_eq!(announced(&conn).await, next);
    assert_eq!(post_rotate(&conn, ack(&next)).await, 204);
    // The control did not keep the new key: the handshake on it fails.
    assert!(accept_as(&c.listener, &c.id, &[&old]).await.is_err());
    // The node comes back on its old key and announces the new one again.
    let (fp, conn) = accept_as(&c.listener, &c.id, &[&old]).await.unwrap();
    assert_eq!(fp, old);
    assert_eq!(key_fp(&dir, "node"), Some(old));
    assert_eq!(announced(&conn).await, next);
    node.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn control_initiated_node_rotation_runs_the_same_sequence() {
    let c = control().await;
    let dir = temp_dir("rotate-asked");
    let old = paired_state(&dir, &c).fingerprint();
    let node = start(&dir, 1);

    let (_, conn) = accept_as(&c.listener, &c.id, &[&old]).await.unwrap();
    assert_eq!(
        post_rotate(&conn, json!({ "rotate_node": true })).await,
        204
    );
    let next = announced(&conn).await;
    assert_eq!(key_fp(&dir, "next"), Some(next.clone()));
    finish(&c, &dir, &conn, &old, &next).await;
    node.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn control_rotation_keeps_both_pins_until_the_new_key_is_seen() {
    let c = control().await;
    let dir = temp_dir("rotate-control");
    let me = paired_state(&dir, &c).fingerprint();
    let node = start(&dir, 1);
    let new_control = Identity::generate("archaic-control");
    let (old_fp, new_fp) = (c.id.fingerprint(), new_control.fingerprint());

    let (_, conn) = accept_as(&c.listener, &c.id, &[&me]).await.unwrap();
    let body = json!({ "rotate_node": false, "control_next_fp": new_fp });
    assert_eq!(post_rotate(&conn, body).await, 204);
    assert_eq!(pin(&dir).control_next_fp, Some(new_fp.clone()));
    drop(conn);

    // Until the node has seen the new key, the old one still works.
    let (_, conn) = accept_as(&c.listener, &c.id, &[&me]).await.unwrap();
    assert_eq!(pin(&dir).control_fp, old_fp);
    drop(conn);
    let (_, conn) = accept_as(&c.listener, &new_control, &[&me]).await.unwrap();
    until("the new control key is the only pin", || {
        let p = pin(&dir);
        p.control_fp == new_fp && p.control_next_fp.is_none()
    })
    .await;
    drop(conn);
    // From then on the old control key is refused.
    assert!(accept_as(&c.listener, &c.id, &[&me]).await.is_err());
    let (_, _conn) = accept_as(&c.listener, &new_control, &[&me]).await.unwrap();
    node.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn key_older_than_365_days_rotates_itself() {
    let c = control().await;
    let dir = temp_dir("rotate-yearly");
    let old = paired_state(&dir, &c).fingerprint();
    let year_ago = SystemTime::now() - Duration::from_secs(366 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(dir.join("node.key"))
        .unwrap()
        .set_modified(year_ago)
        .unwrap();
    let node = start(&dir, now());

    let (_, conn) = accept_as(&c.listener, &c.id, &[&old]).await.unwrap();
    let next = announced(&conn).await;
    assert_eq!(key_fp(&dir, "next"), Some(next.clone()));
    finish(&c, &dir, &conn, &old, &next).await;
    node.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_crash_inside_the_promotion_is_finished_on_load() {
    let c = control().await;
    let dir = temp_dir("rotate-crash");
    paired_state(&dir, &c);
    let next = archaic_deploy_node::rotate(&dir).unwrap();
    // The first rename happened, the second did not: node.key is new, node.crt old.
    std::fs::copy(dir.join("next.key"), dir.join("node.key")).unwrap();
    assert!(Identity::load(&dir, "node").is_err());
    assert_eq!(NodeState::load(&dir).unwrap().me.fingerprint(), next);
    assert_eq!(key_fp(&dir, "node"), Some(next));
    assert!(
        !dir.join("next.key").exists(),
        "a promoted key is not announced again"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_node_restarted_after_the_control_promoted_its_next_key_reconnects_on_it() {
    let c = control().await;
    let dir = temp_dir("rotate-promoted");
    let old = paired_state(&dir, &c).fingerprint();
    // The control stored and promoted the next key, then the node died before
    // its own promotion (or the 101 was lost): node.key and next.key both on disk.
    let next = archaic_deploy_node::rotate(&dir).unwrap();
    let node = start(&dir, 1);
    // The control knows only the new key: the dial on the old one is refused...
    assert!(accept_as(&c.listener, &c.id, &[&next]).await.is_err());
    // ...and the node tries its own next key, and keeps it.
    let (fp, _conn) = accept_as(&c.listener, &c.id, &[&next]).await.unwrap();
    assert_eq!(fp, next);
    until("node.key is the new key", || {
        key_fp(&dir, "node").as_ref() == Some(&next)
    })
    .await;
    assert!(!dir.join("next.key").exists());
    assert_ne!(key_fp(&dir, "node"), Some(old));
    node.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
