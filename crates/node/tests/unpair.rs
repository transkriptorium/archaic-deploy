mod support;

use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_fleet::Limits;
use archaic_deploy_fleet::wire::{NodeApply, Phase};
use archaic_deploy_node::{DESIRED_FILE, NodeState, PolicyHost, RunCfg, run, unpair};
use axum::body::Body;
use axum::http::Request;
use support::fake::{FakeClock, FakeHost, SwitchProbe};
use support::{control, paired_state, temp_dir};

#[tokio::test]
async fn unpair_forgets_the_control_and_leaves_containers() {
    let c = control().await;
    let dir = temp_dir("unpair-plain");
    paired_state(&dir, &c);
    unpair(&dir, None).await.unwrap();
    for f in ["control.json", "node.key", "node.crt"] {
        assert!(!dir.join(f).exists(), "{f}");
    }
    assert_eq!(
        NodeState::load(&dir).unwrap_err(),
        "not paired: run archaic-deploy-node pair <bundle>"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn unpair_stop_stops_only_this_fleets_containers() {
    let c = control().await;
    let dir = temp_dir("unpair");
    paired_state(&dir, &c);
    let host = support::FakeHost::default();
    unpair(&dir, Some(&host)).await.unwrap();
    assert_eq!(*host.stopped.lock().unwrap(), ["mine"]);
    assert!(!dir.join("control.json").exists() && !dir.join("node.key").exists());
    // Without a pin there is no fleet to stop for: refuse, stop nothing.
    let e = unpair(&dir, Some(&host)).await.unwrap_err();
    assert!(e.contains("not paired"), "{e}");
    assert_eq!(host.stopped.lock().unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_control_unpairing_a_node_makes_it_forget_its_pin_and_stop_dialing() {
    let c = control().await;
    let dir = temp_dir("unpair-tunnel");
    let me = paired_state(&dir, &c);
    std::fs::write(
        dir.join(DESIRED_FILE),
        r#"{"plan_id":"p0","deployments":[]}"#,
    )
    .unwrap();
    let fake = FakeHost::default();
    let policy = AgentPolicy::for_node("reg.test", vec![], vec![]).unwrap();
    let host = Arc::new(PolicyHost::new(fake.clone(), policy, "fleet-a".into()).unwrap());
    let node = tokio::spawn(run(
        RunCfg::new(NodeState::load(&dir).unwrap()),
        host,
        Arc::new(SwitchProbe::up()),
        Arc::new(FakeClock::new(1)),
    ));
    let conn = c.node_conn(&me, &Limits::default()).await;
    let res = conn
        .send(
            Request::post("/node/v1/unpair")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), 204);
    // The window before the node exits: a desired set is refused and nothing is rewritten.
    let a = NodeApply {
        plan_id: "p1".into(),
        plan_hash: "h".into(),
        actor: "admin".into(),
        phase: Phase::Start,
        items: vec![],
        deployments: vec![],
        allow_moves: false,
        force_leases: false,
        proceed_without: Default::default(),
    };
    let put = Request::put("/node/v1/desired")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&a).unwrap()))
        .unwrap();
    assert_eq!(conn.send(put).await.unwrap().status(), 410);
    assert!(!dir.join(DESIRED_FILE).exists());
    tokio::time::timeout(Duration::from_secs(5), node)
        .await
        .expect("the node keeps running")
        .unwrap();
    assert!(!dir.join("control.json").exists());
    assert!(
        !dir.join(DESIRED_FILE).exists(),
        "the desired set goes with the pin"
    );
    assert!(
        fake.calls().iter().all(|c| !c.starts_with("stop")),
        "containers left alone"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn pairing_refuses_to_start_over_state_left_by_an_earlier_pairing() {
    let c = control().await;
    let dir = temp_dir("pair-left");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(DESIRED_FILE), "{}").unwrap();
    let bundle = c.bundle(&archaic_deploy_fleet::Secret::generate());
    let e = archaic_deploy_node::pair(&bundle, &dir, 0)
        .await
        .unwrap_err();
    assert!(e.contains("state left over"), "{e}");
    std::fs::remove_dir_all(dir).unwrap();
}
