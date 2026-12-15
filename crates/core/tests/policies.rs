mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use archaic_deploy_core::*;
use support::*;

const URL: &str = "http://127.0.0.1:8300";
const MODEL: &str = "Qwen/Qwen3-VL-8B-Instruct";

struct Rig {
    host: Arc<FakeHost>,
    probe: Arc<FakeProbe>,
    clock: Arc<FakeClock>,
    mgr: Arc<Manager>,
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
    let clock = Arc::new(FakeClock::new(1000));
    let here = HostName::try_new("here").unwrap();
    let mgr = Arc::new(Manager::new(
        BTreeMap::from([(here.clone(), host.clone() as Arc<dyn Host>)]),
        BTreeMap::from([(here, HostSpec::Local)]),
        probe.clone(),
        clock.clone(),
        Timing::default(),
    ));
    Rig {
        host,
        probe,
        clock,
        mgr,
    }
}

fn dep(name: &str, port: u16, policy: &str) -> Deployment {
    file(&[(name, port, policy)]).deployments[0].clone()
}

fn file(ds: &[(&str, u16, &str)]) -> DeploymentsFile {
    let items: Vec<String> = ds
        .iter()
        .map(|(name, port, policy)| {
            format!(
                "{{name: {name}, service: vllm, image: \"v/v:1\", settings: {{model: {MODEL}, max_model_len: 49152, \
                 gpu_memory_utilization: 0.4}}, placement: {{host: here, gpu: 0, port: {port}, bind: 127.0.0.1}}, policy: {policy}}}"
            )
        })
        .collect();
    DeploymentsFile::from_yaml(&format!(
        "hosts:\n  here: {{kind: local}}\ndeployments:\n  - {}\n",
        items.join("\n  - ")
    ))
    .unwrap()
}

fn n(s: &str) -> DeploymentName {
    DeploymentName::try_new(s).unwrap()
}

fn st(r: &Rig) -> Status {
    r.mgr.status(&n("qwen")).unwrap()
}

fn up(r: &Rig) {
    r.probe.set(
        URL,
        Observed {
            health: Some(HealthReport {
                ok: true,
                model: None,
            }),
            models: Some(vec![ModelEntry {
                id: MODEL.into(),
                max_model_len: Some(49152),
            }]),
        },
    );
}

fn down(r: &Rig) {
    r.probe.set(URL, Observed::default());
}

fn starts(r: &Rig) -> usize {
    r.host
        .calls()
        .iter()
        .filter(|c| c.starts_with("start"))
        .count()
}

async fn ready(r: &Rig, policy: &str) {
    r.mgr.deploy(dep("qwen", 8300, policy)).await.unwrap();
    up(r);
    for _ in 0..3 {
        r.mgr.reconcile().await;
    }
    assert_eq!(st(r).state, State::Ready);
}

fn kill(r: &Rig) {
    r.host
        .set_container_state("c-qwen", ContainerState::Exited { code: 1 });
}

#[tokio::test]
async fn always_on_restarts_after_death_with_delay() {
    let r = rig();
    ready(&r, "always_on").await;
    kill(&r);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Failed);
    r.clock.advance(9);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Failed);
    r.clock.advance(1);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Starting);
    assert_eq!((starts(&r), st(&r).restarts), (2, 1));
    // Becoming Ready resets the count.
    for _ in 0..2 {
        r.mgr.reconcile().await;
    }
    assert_eq!((st(&r).state, st(&r).restarts), (State::Ready, 0));
}

#[tokio::test]
async fn always_on_gives_up_after_max_restarts() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "always_on")).await.unwrap();
    for _ in 0..5 {
        kill(&r);
        r.mgr.reconcile().await;
        r.clock.advance(10);
        r.mgr.reconcile().await;
        assert_eq!(st(&r).state, State::Starting);
    }
    kill(&r);
    r.mgr.reconcile().await;
    r.clock.advance(3600);
    r.mgr.reconcile().await;
    assert_eq!((st(&r).state, st(&r).restarts), (State::Failed, 5));
    assert!(
        st(&r)
            .last_failure
            .unwrap()
            .starts_with("gave up after 5 restarts")
    );
    assert_eq!(starts(&r), 6);
}

#[tokio::test]
async fn always_on_restarts_when_unhealthy_ten_minutes() {
    let r = rig();
    ready(&r, "always_on").await;
    down(&r);
    r.mgr.reconcile().await; // t0: Ready drops to Loading
    assert_eq!(st(&r).state, State::Loading);
    r.clock.advance(599);
    r.mgr.reconcile().await;
    assert_eq!((st(&r).state, starts(&r)), (State::Loading, 1));
    r.clock.advance(1);
    r.mgr.reconcile().await;
    assert_eq!((st(&r).state, starts(&r)), (State::Starting, 2));
    assert!(r.host.calls().contains(&"stop c-qwen".to_string()));
}

#[tokio::test]
async fn on_demand_is_not_restarted() {
    let r = rig();
    ready(&r, "on_demand").await;
    kill(&r);
    r.mgr.reconcile().await;
    r.clock.advance(3600);
    r.mgr.reconcile().await;
    assert_eq!((st(&r).state, starts(&r)), (State::Failed, 1));
}

#[tokio::test]
async fn idle_stop_stops_after_the_minutes() {
    let r = rig();
    ready(&r, "{kind: on_demand, idle_stop_minutes: 30}").await;
    r.mgr.touch(&n("qwen"));
    r.clock.advance(29 * 60);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
    r.clock.advance(60);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Stopped);
    assert!(r.host.calls().contains(&"stop c-qwen".to_string()));
}

#[tokio::test]
async fn a_load_longer_than_idle_stop_does_not_count_as_idle() {
    let r = rig();
    r.mgr
        .deploy(dep("qwen", 8300, "{kind: on_demand, idle_stop_minutes: 2}"))
        .await
        .unwrap();
    r.clock.advance(146);
    up(&r);
    for _ in 0..3 {
        r.mgr.reconcile().await;
    }
    assert_eq!(st(&r).state, State::Ready);
    r.clock.advance(119);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
    r.clock.advance(1);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Stopped);
}

#[tokio::test]
async fn touch_postpones_idle_stop() {
    let r = rig();
    ready(&r, "{kind: on_demand, idle_stop_minutes: 30}").await;
    r.clock.advance(29 * 60);
    r.mgr.touch(&n("qwen"));
    r.clock.advance(29 * 60);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
}

#[tokio::test]
async fn no_idle_stop_by_default() {
    let r = rig();
    ready(&r, "on_demand").await;
    r.clock.advance(86400);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
}

#[tokio::test]
async fn fit_refusal_is_not_retried_by_always_on() {
    let r = rig();
    r.host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 100,
        holders: vec![],
    }]);
    assert!(r.mgr.deploy(dep("qwen", 8300, "always_on")).await.is_err());
    assert_eq!(st(&r).state, State::Failed);
    r.clock.advance(3600);
    r.mgr.reconcile().await;
    assert_eq!(
        (st(&r).state, starts(&r), st(&r).restarts),
        (State::Failed, 0, 0)
    );
}

#[tokio::test]
async fn mismatch_is_not_retried_by_always_on() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "always_on")).await.unwrap();
    r.probe.set(
        URL,
        Observed {
            health: Some(HealthReport {
                ok: true,
                model: None,
            }),
            models: Some(vec![ModelEntry {
                id: "other/model".into(),
                max_model_len: Some(49152),
            }]),
        },
    );
    r.mgr.reconcile().await;
    r.clock.advance(3600);
    r.mgr.reconcile().await;
    assert_eq!((st(&r).state, starts(&r)), (State::Failed, 1));
}

#[tokio::test]
async fn a_restart_that_hits_a_dead_host_is_tried_again() {
    let r = rig();
    ready(&r, "always_on").await;
    kill(&r);
    r.mgr.reconcile().await;
    r.host.set_down(true);
    r.clock.advance(10);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Pending);
    r.host.set_down(false);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Starting);
}

#[tokio::test]
async fn apply_replaces_a_changed_declaration() {
    let r = rig();
    r.mgr
        .apply(&file(&[("qwen", 8300, "always_on")]))
        .await
        .unwrap();
    r.clock.advance(5);
    r.mgr.touch(&n("qwen"));
    let mut changed = file(&[("qwen", 8300, "always_on")]);
    changed.deployments[0].image = ImageRef::try_new("v/v:2").unwrap();
    r.mgr.apply(&changed).await.unwrap();
    let calls = r.host.calls();
    assert_eq!(calls.iter().filter(|c| *c == "stop c-qwen").count(), 1);
    assert_eq!(starts(&r), 2);
    // A redeploy resets the counters.
    assert_eq!((st(&r).restarts, st(&r).last_used), (0, None));
    // The same file again changes nothing.
    r.mgr.apply(&changed).await.unwrap();
    assert_eq!(starts(&r), 2);
}

#[tokio::test]
async fn apply_stops_and_forgets_a_dropped_declaration() {
    let r = rig();
    r.mgr
        .apply(&file(&[
            ("qwen", 8300, "always_on"),
            ("other", 8301, "on_demand"),
        ]))
        .await
        .unwrap();
    r.mgr
        .apply(&file(&[("other", 8301, "on_demand")]))
        .await
        .unwrap();
    assert!(r.mgr.status(&n("qwen")).is_none());
    assert!(r.host.calls().contains(&"stop c-qwen".to_string()));
    assert!(r.mgr.status(&n("other")).is_some());
}

#[tokio::test]
async fn apply_leaves_a_launching_deployment_alone() {
    let r = rig();
    let gate = Arc::new(tokio::sync::Notify::new());
    r.host.set_start_gate(Some(gate.clone()));
    let m = r.mgr.clone();
    let launch = tokio::spawn(async move { m.apply(&file(&[("qwen", 8300, "always_on")])).await });
    while !r.host.calls().iter().any(|c| c.starts_with("start")) {
        tokio::task::yield_now().await;
    }
    assert!(
        r.mgr
            .apply(&file(&[("other", 8301, "on_demand")]))
            .await
            .is_err()
    );
    gate.notify_one();
    launch.await.unwrap().unwrap();
    assert!(r.mgr.status(&n("qwen")).is_some());
}

#[tokio::test(start_paused = true)]
async fn run_stops_on_shutdown_signal() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    up(&r);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(r.mgr.clone().run(rx));
    // Ticks at 0, 15 and 30 s of the paused clock walk Starting to Ready.
    tokio::time::sleep(std::time::Duration::from_secs(31)).await;
    assert!(!task.is_finished());
    assert_eq!(st(&r).state, State::Ready);
    tx.send(true).unwrap();
    task.await.unwrap();
    // Shutdown does not stop containers.
    assert!(!r.host.calls().iter().any(|c| c.starts_with("stop")));
    assert_eq!(st(&r).state, State::Ready);
}

#[tokio::test]
async fn a_held_lease_keeps_the_model_past_idle_stop() {
    let r = rig();
    ready(&r, "{kind: on_demand, idle_stop_minutes: 30}").await;
    let lease = r.mgr.lease(&n("qwen"));
    r.clock.advance(3600);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
    drop(lease); // counts as use
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
    r.clock.advance(30 * 60);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Stopped);
}

#[tokio::test]
async fn status_reports_active_leases() {
    let r = rig();
    ready(&r, "{kind: on_demand, idle_stop_minutes: 30}").await;
    let lease = r.mgr.lease(&n("qwen"));
    assert_eq!(st(&r).leases, 1);
    drop(lease);
    assert_eq!(st(&r).leases, 0);
}

#[tokio::test]
async fn a_bad_edit_leaves_the_old_deployment_running() {
    let r = rig();
    r.mgr
        .apply(&file(&[("qwen", 8300, "always_on")]))
        .await
        .unwrap();
    // The edited declaration collides on port with an API-created deployment.
    r.mgr.deploy(dep("api", 8305, "on_demand")).await.unwrap();
    let bad = file(&[("qwen", 8305, "always_on")]);
    assert!(r.mgr.apply(&bad).await.is_err());
    assert_eq!(st(&r).state, State::Starting);
    assert!(!r.host.calls().contains(&"stop c-qwen".to_string()));
    assert_eq!(starts(&r), 2);
}

#[tokio::test]
async fn apply_leaves_api_created_deployments_alone() {
    let r = rig();
    r.mgr.deploy(dep("api", 8305, "on_demand")).await.unwrap();
    r.mgr
        .apply(&file(&[("qwen", 8300, "on_demand")]))
        .await
        .unwrap();
    assert!(r.mgr.status(&n("api")).is_some());
    // A file declaration over an API name is refused and the API one untouched.
    let clash = file(&[("api", 8306, "on_demand")]);
    assert!(r.mgr.apply(&clash).await.is_err());
    assert_eq!(
        r.mgr.status(&n("api")).unwrap().url.unwrap().port(),
        Some(8305)
    );
    // Redeploying a file-declared name makes it API-created: a later apply keeps it.
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    r.mgr
        .apply(&file(&[("other", 8301, "on_demand")]))
        .await
        .ok();
    assert!(r.mgr.status(&n("qwen")).is_some());
}

#[tokio::test]
async fn a_dead_host_is_retried_with_delay_and_the_cap() {
    let r = rig();
    r.host.set_down(true);
    r.mgr
        .apply(&file(&[("qwen", 8300, "always_on")]))
        .await
        .ok();
    assert_eq!(st(&r).state, State::Pending);
    for _ in 0..20 {
        r.mgr.reconcile().await; // same instant: at most one retry
    }
    assert_eq!(st(&r).restarts, 1);
    for _ in 0..10 {
        r.clock.advance(10);
        r.mgr.reconcile().await;
    }
    let s = st(&r);
    assert_eq!(s.restarts, 5);
    assert!(
        s.last_failure
            .unwrap()
            .starts_with("gave up after 5 restarts")
    );
}

#[tokio::test]
async fn an_old_lease_does_not_release_the_redeployed_entry() {
    let r = rig();
    ready(&r, "{kind: on_demand, idle_stop_minutes: 30}").await;
    let old = r.mgr.lease(&n("qwen"));
    r.mgr
        .deploy(dep(
            "qwen",
            8300,
            "{kind: on_demand, idle_stop_minutes: 30}",
        ))
        .await
        .unwrap();
    up(&r);
    for _ in 0..3 {
        r.mgr.reconcile().await;
    }
    let new = r.mgr.lease(&n("qwen"));
    drop(old);
    r.clock.advance(3600);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
    drop(new);
}

#[tokio::test]
async fn adopt_records_an_always_on_deployment_and_launches_nothing() {
    let r = rig();
    r.mgr
        .adopt(&file(&[("qwen", 8300, "always_on")]))
        .await
        .unwrap();
    assert_eq!(starts(&r), 0);
    assert_eq!(st(&r).state, State::Pending);
}

#[tokio::test]
async fn a_no_launch_manager_never_launches_from_reconcile() {
    let r = rig();
    r.mgr.set_launch(false);
    r.mgr
        .adopt(&file(&[("qwen", 8300, "always_on")]))
        .await
        .unwrap();
    r.clock.advance(100);
    r.mgr.reconcile().await;
    r.mgr.reconcile().await;
    assert_eq!(starts(&r), 0);
}
