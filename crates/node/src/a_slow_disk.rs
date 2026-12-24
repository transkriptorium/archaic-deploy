//! The disk stands still while the node writes, and the tunnel must not. With real containers and a disk made slow, the tunnel broke in
//! most rounds; here the write waits until the test lets it go.

#[path = "../tests/support/mod.rs"]
mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{Action, Deployment, PlanItem};
use archaic_deploy_fleet::Limits;
use archaic_deploy_fleet::wire::{NodeApply, Phase};
use axum::body::Body;
use axum::http::Request;
use support::fake::{FakeClock, FakeHost, SwitchProbe};

use crate::{NodeState, PolicyHost, RunCfg, run};

/// Whoever holds it lets no write through.
static DISK: Mutex<()> = Mutex::new(());
/// A write has begun.
static WRITES: AtomicBool = AtomicBool::new(false);

/// Every write of the node comes by here.
pub(crate) fn stand_still() {
    WRITES.store(true, Ordering::SeqCst);
    drop(DISK.lock().unwrap_or_else(PoisonError::into_inner));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_disk_that_stands_still_does_not_hold_up_the_tunnel() {
    let control = support::control().await;
    let dir = support::temp_dir("slow-disk");
    let me = support::paired_state(&dir, &control);
    let mut cfg = RunCfg::new(NodeState::load(&dir).unwrap());
    cfg.poll = Duration::from_millis(10);
    // the node has one thread of its own: whatever blocks it blocks everything
    std::thread::spawn(move || {
        let policy = AgentPolicy::for_node("reg.test", vec![], vec![]).unwrap();
        let host = PolicyHost::new(FakeHost::default(), policy, "fleet-a".into()).unwrap();
        let node = run(
            cfg,
            Arc::new(host),
            Arc::new(SwitchProbe::up()),
            Arc::new(FakeClock::new(1)),
        );
        let mut rt = tokio::runtime::Builder::new_current_thread();
        rt.enable_all().build().unwrap().block_on(node);
    });
    let conn = control.node_conn(&me, &Limits::default()).await;
    let d: Deployment = serde_json::from_value(serde_json::json!({
        "name": "a", "service": "kraken", "image": format!("reg.test/a@sha256:{}", "a".repeat(64)),
        "settings": {"gpu_memory_mib": 0},
        "placement": {"host": "node1", "gpu": 0, "port": 8300, "bind": "127.0.0.1", "cpu_only": true},
        "policy": "always_on",
    }))
    .unwrap();
    let item = PlanItem {
        name: d.name.clone(),
        action: Action::Create,
        host: d.placement.host.clone(),
        from: None,
        to: Some(d.placement.clone()),
        container: None,
        leases: None,
        reason: String::new(),
        interrupts: None,
    };
    let a = NodeApply {
        plan_id: "p1".into(),
        plan_hash: "h".into(),
        actor: "admin".into(),
        phase: Phase::Start,
        items: vec![item],
        deployments: vec![d],
        allow_moves: false,
        force_leases: false,
        proceed_without: Default::default(),
    };
    let still = DISK.lock().unwrap_or_else(PoisonError::into_inner);
    WRITES.store(false, Ordering::SeqCst);
    let req = Request::put("/node/v1/desired").header("content-type", "application/json");
    let req = req
        .body(Body::from(serde_json::to_vec(&a).unwrap()))
        .unwrap();
    assert_eq!(conn.send(req).await.unwrap().status(), 202);
    let begun = async {
        while !WRITES.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let begun = tokio::time::timeout(Duration::from_secs(20), begun).await;
    begun.expect("the node writes down what it runs");
    // on the way of every call
    let req = Request::get("/svc/nobody/x").body(Body::empty()).unwrap();
    let answer = conn.send_within(req, Duration::from_secs(5)).await;
    drop(still);
    assert_eq!(answer.expect("the tunnel answers meanwhile").status(), 404);
    let _ = std::fs::remove_dir_all(dir);
}
