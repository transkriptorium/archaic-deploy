mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use archaic_deploy_core::*;
use support::*;

const URL: &str = "http://127.0.0.1:8300";
const MODEL: &str = "Qwen/Qwen3-VL-8B-Instruct";

struct Rig {
    host: Arc<FakeHost>,
    far: Arc<FakeHost>,
    probe: Arc<FakeProbe>,
    clock: Arc<FakeClock>,
    mgr: Manager,
}

fn rig() -> Rig {
    let host = Arc::new(FakeHost::new());
    host.set_gpus(vec![gpu(24000, vec![])]);
    let probe = Arc::new(FakeProbe::new());
    let clock = Arc::new(FakeClock::new(1000));
    let far = Arc::new(FakeHost::new());
    far.set_gpus(vec![gpu(24000, vec![])]);
    let hn = |s| HostName::try_new(s).unwrap();
    let hosts: BTreeMap<HostName, Arc<dyn Host>> = BTreeMap::from([
        (hn("here"), host.clone() as Arc<dyn Host>),
        (hn("far"), far.clone() as Arc<dyn Host>),
    ]);
    let specs = BTreeMap::from([
        (hn("here"), HostSpec::Local),
        (
            hn("far"),
            HostSpec::Agent {
                url: "http://10.0.0.5:9000".parse().unwrap(),
                key_env: "ARCHAIC_DEPLOY_KEY_FAR".into(),
            },
        ),
    ]);
    let mgr = Manager::new(
        hosts,
        specs,
        probe.clone(),
        clock.clone(),
        Timing::default(),
    );
    Rig {
        host,
        far,
        probe,
        clock,
        mgr,
    }
}

fn gpu(free_mib: u64, holders: Vec<GpuHolder>) -> GpuInfo {
    GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib,
        holders,
    }
}

fn yaml(name: &str, port: u16, host: &str, policy: &str) -> String {
    let bind = if host == "far" {
        "10.0.0.5"
    } else {
        "127.0.0.1"
    };
    format!(
        "{{name: {name}, service: vllm, image: \"v/v:1\", settings: {{model: {MODEL}, max_model_len: 49152, \
         gpu_memory_utilization: 0.5}}, placement: {{host: {host}, gpu: 0, port: {port}, bind: {bind}}}, policy: {policy}}}"
    )
}

fn file(deployments: &[String]) -> DeploymentsFile {
    DeploymentsFile::from_yaml(&format!(
        "hosts:\n  here: {{kind: local}}\n  far: {{kind: agent, url: \"http://10.0.0.5:9000\", key_env: ARCHAIC_DEPLOY_KEY_FAR}}\ndeployments:\n  - {}\n",
        deployments.join("\n  - ")
    ))
    .unwrap()
}

fn dep(name: &str, port: u16, host: &str) -> Deployment {
    let f = file(&[yaml(name, port, "here", "on_demand")]);
    let mut d = f.deployments[0].clone();
    d.placement.host = HostName::try_new(host).unwrap();
    d
}

fn n(s: &str) -> DeploymentName {
    DeploymentName::try_new(s).unwrap()
}

fn health() -> Option<HealthReport> {
    Some(HealthReport {
        ok: true,
        model: None,
    })
}

fn models(id: &str, len: u32) -> Option<Vec<ModelEntry>> {
    Some(vec![ModelEntry {
        id: id.into(),
        max_model_len: Some(len),
    }])
}

fn state(r: &Rig, name: &str) -> State {
    r.mgr.status(&n(name)).unwrap().state
}

#[tokio::test]
async fn deploy_reaches_ready_in_three_reconciles() {
    let r = rig();
    let st = r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    assert_eq!(st.state, State::Starting);
    assert_eq!(st.started_at, Some(1000));
    assert_eq!(st.gpu_memory_mib, Some(12000));
    assert_eq!(st.url.unwrap().as_str(), "http://127.0.0.1:8300/");
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Starting);
    r.probe.set(
        URL,
        Observed {
            health: health(),
            models: None,
        },
    );
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Loading);
    r.mgr.reconcile().await; // still loading: no HealthUp while Loading
    assert_eq!(state(&r, "qwen"), State::Loading);
    r.probe.set(
        URL,
        Observed {
            health: health(),
            models: models(MODEL, 49152),
        },
    );
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Ready);
}

#[tokio::test]
async fn wrong_model_fails_fast_and_stops_the_container() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.host.set_logs(&["loading", "API_TOKEN=abc123"]);
    r.probe.set(
        URL,
        Observed {
            health: health(),
            models: models("other/model", 49152),
        },
    );
    r.mgr.reconcile().await;
    let st = r.mgr.status(&n("qwen")).unwrap();
    assert_eq!(st.state, State::Failed);
    let why = st.last_failure.unwrap();
    // a log can hold secrets, and a reason goes into answers and records: only the way to the log is told
    let way = "its log is gone with it; `docker logs -f archaic-deploy-qwen-";
    assert!(why.contains("other/model") && why.contains(way), "{why}");
    assert!(!why.contains("abc123"), "{why}");
    assert!(r.host.calls().contains(&"stop c-qwen".to_string()));
    // A mismatch is never retried by a later pass.
    r.mgr.reconcile().await;
    assert_eq!(
        r.host
            .calls()
            .iter()
            .filter(|c| c.starts_with("start"))
            .count(),
        1
    );
}

#[tokio::test]
async fn too_short_context_is_a_mismatch() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.probe.set(
        URL,
        Observed {
            health: health(),
            models: models(MODEL, 4096),
        },
    );
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Failed);
}

#[tokio::test]
async fn fit_refusal_names_the_holder_and_starts_nothing() {
    let r = rig();
    let holder = GpuHolder {
        pid: Some(4242),
        name: "python".into(),
        used_mib: 15000,
        container: None,
    };
    r.host.set_gpus(vec![gpu(9000, vec![holder])]);
    let err = r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap_err();
    assert!(matches!(err, ManagerError::Fit(_)));
    assert!(err.to_string().contains("python"), "{err}");
    let st = r.mgr.status(&n("qwen")).unwrap();
    assert_eq!(st.state, State::Failed);
    assert!(st.last_failure.unwrap().contains("python"));
    assert!(r.host.calls().is_empty(), "{:?}", r.host.calls());
}

#[tokio::test]
async fn a_container_someone_removed_stays_away() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.host
        .set_container_state("c-qwen", ContainerState::Missing);
    r.mgr.reconcile().await;
    let s = r.mgr.status(&n("qwen")).unwrap();
    assert_eq!((s.state, s.held), (State::Stopped, true));
    assert!(s.last_failure.unwrap().contains("removed by someone else"));
}

#[tokio::test]
async fn exited_container_reason_has_the_exit_code() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.host.set_logs(&["API_TOKEN=abc123"]);
    r.host
        .set_container_state("c-qwen", ContainerState::Exited { code: 137 });
    r.mgr.reconcile().await;
    let why = r.mgr.status(&n("qwen")).unwrap().last_failure.unwrap();
    let way = "`docker logs archaic-deploy-qwen-";
    assert!(why.contains("137") && why.contains(way), "{why}");
    assert!(!why.contains("abc123"), "{why}");
}

#[tokio::test]
async fn start_timeout_fails_while_starting_and_while_loading() {
    for loading in [false, true] {
        let r = rig();
        r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
        if loading {
            r.probe.set(
                URL,
                Observed {
                    health: health(),
                    models: None,
                },
            );
            r.mgr.reconcile().await;
            assert_eq!(state(&r, "qwen"), State::Loading);
        }
        r.clock.advance(1199);
        r.mgr.reconcile().await;
        assert_ne!(state(&r, "qwen"), State::Failed);
        r.clock.advance(2);
        r.mgr.reconcile().await;
        assert_eq!(state(&r, "qwen"), State::Failed);
        assert!(r.host.calls().contains(&"stop c-qwen".to_string()));
    }
}

#[tokio::test]
async fn ready_deployment_that_goes_down_returns_to_loading() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.probe.set(
        URL,
        Observed {
            health: health(),
            models: models(MODEL, 49152),
        },
    );
    r.mgr.reconcile().await;
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Ready);
    r.clock.advance(5000);
    r.probe.set(URL, Observed::default());
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Loading);
    r.mgr.reconcile().await; // the wait restarts at the drop, so no instant timeout
    assert_eq!(state(&r, "qwen"), State::Loading);
}

#[tokio::test]
async fn apply_adopts_a_running_labelled_container_without_starting_another() {
    let r = rig();
    r.host.add_container("abc", "qwen", ContainerState::Running);
    r.mgr
        .apply(&file(&[yaml("qwen", 8300, "here", "always_on")]))
        .await
        .unwrap();
    assert_eq!(state(&r, "qwen"), State::Starting);
    assert!(r.host.calls().iter().all(|c| !c.starts_with("start")));
    r.probe.set(
        URL,
        Observed {
            health: health(),
            models: models(MODEL, 49152),
        },
    );
    r.mgr.reconcile().await;
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Ready);
}

#[tokio::test]
async fn adopt_leaves_a_running_container_starting_until_a_reconcile_probes_it() {
    let r = rig();
    r.host.add_container("abc", "qwen", ContainerState::Running);
    r.mgr
        .adopt(&file(&[yaml("qwen", 8300, "here", "always_on")]))
        .await
        .unwrap();
    assert_eq!(state(&r, "qwen"), State::Starting);
    r.probe.set(
        URL,
        Observed {
            health: health(),
            models: models(MODEL, 49152),
        },
    );
    r.mgr.reconcile().await;
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Ready);
}

#[tokio::test]
async fn apply_starts_always_on_and_leaves_on_demand_pending() {
    let r = rig();
    let f = file(&[
        yaml("a", 8300, "here", "always_on"),
        yaml("b", 8301, "here", "on_demand"),
    ]);
    r.mgr.apply(&f).await.unwrap();
    assert_eq!(state(&r, "a"), State::Starting);
    assert_eq!(state(&r, "b"), State::Pending);
}

#[tokio::test]
async fn apply_ignores_foreign_and_exited_containers() {
    let r = rig();
    r.host
        .add_container("x", "someone-else", ContainerState::Running);
    r.host
        .add_container("y", "qwen", ContainerState::Exited { code: 1 });
    r.mgr
        .apply(&file(&[yaml("qwen", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    assert_eq!(r.mgr.statuses().len(), 1);
    assert_eq!(state(&r, "qwen"), State::Pending);
}

#[tokio::test]
async fn stop_then_start_again() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    assert_eq!(r.mgr.stop(&n("qwen")).await.unwrap().state, State::Stopped);
    // again: it is what was asked for
    assert_eq!(r.mgr.stop(&n("qwen")).await.unwrap().state, State::Stopped);
    let st = r.mgr.start(&n("qwen")).await.unwrap();
    assert_eq!(st.state, State::Starting);
    assert_eq!(st.restarts, 1);
    assert!(matches!(
        r.mgr.start(&n("qwen")).await,
        Err(ManagerError::BadState(..))
    ));
}

#[tokio::test]
async fn redeploy_replaces_itself_without_colliding() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    assert_eq!(r.mgr.statuses().len(), 1);
    let calls = r.host.calls();
    assert_eq!(calls.iter().filter(|c| c.starts_with("start")).count(), 2);
    assert!(calls.contains(&"stop c-qwen".to_string()));
    // A different deployment on the same port still collides.
    let err = r.mgr.deploy(dep("other", 8300, "here")).await.unwrap_err();
    assert!(matches!(err, ManagerError::Config(_)), "{err}");
}

#[tokio::test]
async fn logs_return_the_tail() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.host.set_logs(&["a", "b", "c"]);
    assert_eq!(r.mgr.logs(&n("qwen"), 2).await.unwrap(), ["b", "c"]);
    assert!(matches!(
        r.mgr.logs(&n("nope"), 2).await,
        Err(ManagerError::UnknownDeployment(_))
    ));
}

#[tokio::test]
async fn unknown_host_is_an_error() {
    let r = rig();
    let err = r
        .mgr
        .deploy(dep("qwen", 8300, "elsewhere"))
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::UnknownHost(_)));
    assert!(r.mgr.statuses().is_empty());
}

#[tokio::test]
async fn touch_sets_last_used() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    assert_eq!(r.mgr.status(&n("qwen")).unwrap().last_used, None);
    r.clock.set(4000);
    r.mgr.touch(&n("qwen"));
    assert_eq!(r.mgr.status(&n("qwen")).unwrap().last_used, Some(4000));
}

#[tokio::test]
async fn deploy_onto_an_agent_with_a_loopback_bind_is_refused_before_any_apply() {
    let r = rig();
    let mut d = dep("qwen", 8300, "here");
    d.placement.host = HostName::try_new("far").unwrap();
    let err = r.mgr.deploy(d).await.unwrap_err();
    assert!(matches!(err, ManagerError::Config(_)), "{err}");
    assert!(r.far.calls().is_empty());
}

#[tokio::test]
async fn a_host_with_a_handle_but_no_spec_is_unknown() {
    let hosts: BTreeMap<HostName, Arc<dyn Host>> = BTreeMap::from([(
        HostName::try_new("here").unwrap(),
        Arc::new(FakeHost::new()) as Arc<dyn Host>,
    )]);
    let mgr = Manager::new(
        hosts,
        BTreeMap::new(),
        Arc::new(FakeProbe::new()),
        Arc::new(FakeClock::new(0)),
        Timing::default(),
    );
    let err = mgr.deploy(dep("qwen", 8300, "here")).await.unwrap_err();
    assert!(matches!(err, ManagerError::UnknownHost(_)), "{err}");
}

#[tokio::test]
async fn a_dead_host_does_not_stop_apply_on_the_others() {
    let r = rig();
    r.far.set_down(true);
    let f = file(&[
        yaml("a", 8300, "here", "always_on"),
        yaml("b", 8301, "far", "always_on"),
    ]);
    let err = r.mgr.apply(&f).await.unwrap_err();
    assert!(err.to_string().contains("far"), "{err}");
    assert_eq!(state(&r, "a"), State::Starting);
    let b = r.mgr.status(&n("b")).unwrap();
    assert_eq!(b.state, State::Pending);
    assert!(b.last_failure.unwrap().contains("down"));
}

#[tokio::test]
async fn a_start_error_is_kept_in_last_failure() {
    let r = rig();
    r.mgr
        .apply(&file(&[yaml("a", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    r.host.set_down(true);
    assert!(matches!(
        r.mgr.start(&n("a")).await,
        Err(ManagerError::Host(_))
    ));
    assert!(
        r.mgr
            .status(&n("a"))
            .unwrap()
            .last_failure
            .unwrap()
            .contains("down")
    );
}

#[tokio::test]
async fn two_concurrent_starts_reach_the_host_once() {
    let r = rig();
    r.mgr
        .apply(&file(&[yaml("a", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    let a = n("a");
    let (x, y) = tokio::join!(r.mgr.start(&a), r.mgr.start(&a));
    assert_eq!(x.is_ok() as u8 + y.is_ok() as u8, 1, "{x:?} {y:?}");
    assert_eq!(
        r.host
            .calls()
            .iter()
            .filter(|c| c.starts_with("start"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_failed_stop_keeps_the_container_for_the_next_start() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.host.set_stop_fails(true);
    r.probe.set(
        URL,
        Observed {
            health: health(),
            models: models("other/model", 49152),
        },
    );
    r.mgr.reconcile().await;
    let why = r.mgr.status(&n("qwen")).unwrap().last_failure.unwrap();
    assert!(why.contains("stop failed"), "{why}");
    r.host.set_stop_fails(false);
    r.mgr.start(&n("qwen")).await.unwrap();
    let calls = r.host.calls();
    let stops = calls.iter().filter(|c| *c == "stop c-qwen").count();
    assert_eq!(stops, 2, "{calls:?}"); // the failed one, then the retry before restarting
}

#[tokio::test]
async fn a_container_on_the_wrong_host_is_not_adopted() {
    let r = rig();
    r.far.add_container("abc", "qwen", ContainerState::Running);
    r.mgr
        .apply(&file(&[yaml("qwen", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    assert_eq!(state(&r, "qwen"), State::Pending);
}

#[tokio::test]
async fn by_default_a_stale_hash_container_is_adopted_as_before() {
    // The agent and server: upgrading them must restart nothing.
    let r = rig();
    r.host.add_container("abc", "qwen", ContainerState::Running);
    r.host
        .set_container_label("abc", LABEL_SPEC_HASH, "another-spec");
    r.mgr
        .apply(&file(&[yaml("qwen", 8300, "here", "always_on")]))
        .await
        .unwrap();
    assert_eq!(state(&r, "qwen"), State::Starting);
    assert!(r.host.calls().is_empty(), "{:?}", r.host.calls());
}

#[tokio::test]
async fn by_hash_a_container_of_another_spec_hash_is_not_adopted() {
    let r = rig();
    r.mgr.set_adopt_by_hash(true);
    r.host.add_container("abc", "qwen", ContainerState::Running);
    r.host
        .set_container_label("abc", LABEL_SPEC_HASH, "another-spec");
    r.mgr
        .adopt(&file(&[yaml("qwen", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    assert_eq!(state(&r, "qwen"), State::Pending);
}

#[tokio::test]
async fn a_cancelled_launch_does_not_wedge_the_deployment() {
    let r = rig();
    r.mgr
        .apply(&file(&[yaml("a", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    r.host
        .set_start_gate(Some(Arc::new(tokio::sync::Notify::new())));
    let a = n("a");
    let hung = tokio::time::timeout(std::time::Duration::from_millis(20), r.mgr.start(&a)).await;
    assert!(hung.is_err());
    r.host.set_start_gate(None);
    assert_eq!(r.mgr.start(&a).await.unwrap().state, State::Starting);
}

#[tokio::test]
async fn apply_validates_like_deploy() {
    let r = rig();
    let mut f = file(&[yaml("a", 8300, "far", "always_on")]);
    f.deployments[0].placement.bind = BindAddr::new("127.0.0.1".parse().unwrap()).unwrap();
    let err = r.mgr.apply(&f).await.unwrap_err();
    assert!(matches!(err, ManagerError::Apply(_)), "{err}");
    assert!(r.mgr.statuses().is_empty());
    assert!(r.far.calls().is_empty());
}

#[tokio::test]
async fn a_container_started_after_the_deployment_changed_is_stopped() {
    let r = rig();
    r.mgr
        .apply(&file(&[yaml("a", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    r.host.set_start_gate(Some(gate.clone()));
    let a = n("a");
    let (res, ()) = tokio::join!(r.mgr.start(&a), async {
        while !r.host.calls().iter().any(|c| c.starts_with("start")) {
            tokio::task::yield_now().await;
        }
        r.mgr.stop(&a).await.unwrap();
        gate.notify_one();
    });
    assert!(matches!(res, Err(ManagerError::BadState(..))), "{res:?}");
    assert!(r.host.calls().contains(&"stop c-a".to_string()));
    assert!(r.mgr.status(&a).unwrap().last_failure.is_some());
}

#[tokio::test]
async fn deploy_is_refused_while_a_launch_is_in_flight() {
    let r = rig();
    r.mgr
        .apply(&file(&[yaml("a", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    r.host.set_start_gate(Some(gate.clone()));
    let a = n("a");
    let (started, refused) = tokio::join!(r.mgr.start(&a), async {
        while !r.host.calls().iter().any(|c| c.starts_with("start")) {
            tokio::task::yield_now().await;
        }
        let refused = r.mgr.deploy(dep("a", 8300, "here")).await;
        gate.notify_one();
        refused
    });
    assert!(started.is_ok());
    assert!(
        matches!(refused, Err(ManagerError::BadState(..))),
        "{refused:?}"
    );
    r.host.set_start_gate(None);
    assert!(r.mgr.deploy(dep("a", 8300, "here")).await.is_ok());
}

#[tokio::test]
async fn a_missing_host_handle_is_kept_in_last_failure() {
    let specs = BTreeMap::from([(HostName::try_new("here").unwrap(), HostSpec::Local)]);
    let mgr = Manager::new(
        BTreeMap::new(),
        specs,
        Arc::new(FakeProbe::new()),
        Arc::new(FakeClock::new(0)),
        Timing::default(),
    );
    mgr.apply(&file(&[yaml("a", 8300, "here", "on_demand")]))
        .await
        .unwrap();
    let a = n("a");
    assert!(matches!(
        mgr.start(&a).await,
        Err(ManagerError::UnknownHost(_))
    ));
    assert!(
        mgr.status(&a)
            .unwrap()
            .last_failure
            .unwrap()
            .contains("here")
    );
}

#[tokio::test]
async fn manager_launch_uses_the_files_fleet() {
    let r = rig();
    r.mgr.set_fleet(Some("f1".into()));
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    let s = &r.host.started()[0];
    assert_eq!(s.labels[LABEL_FLEET], "f1");
    assert!(s.labels.contains_key(LABEL_SPEC_HASH));
}

#[tokio::test]
async fn combined_host_forwards_pull() {
    let host = CombinedHost {
        runtime: FakeHost::new(),
        gpus: FakeHost::new(),
    };
    host.pull("reg.test/archaic/x@sha256:00").await.unwrap();
    assert_eq!(host.runtime.calls(), ["pull reg.test/archaic/x@sha256:00"]);
    assert!(host.gpus.calls().is_empty());
}

/// On a node a new one that never got ready may have the room of the one that has to come back. An apply never takes it.
#[tokio::test]
async fn a_node_makes_room_from_what_is_left_of_the_same_deployment() {
    for beside in [false, true] {
        let r = rig();
        r.mgr.set_adopt_by_hash(true);
        r.mgr.set_beside(beside);
        r.host
            .add_container("left", "qwen", ContainerState::Running);
        r.host
            .set_container_label("left", LABEL_SPEC_HASH, "of another content");
        r.host
            .add_container("theirs", "other", ContainerState::Running);
        r.host.set_gpus(vec![gpu(10, vec![])]);
        let _ = r
            .mgr
            .apply(&file(&[yaml("qwen", 8300, "here", "always_on")]))
            .await;
        let want: &[&str] = if beside { &[] } else { &["stop left"] };
        assert_eq!(r.host.calls(), want);
    }
}

/// What stops on a node, a phase of a plan has stopped.
#[tokio::test]
async fn a_node_forgets_a_deployment_without_stopping_it() {
    for node in [true, false] {
        let r = rig();
        r.mgr.set_adopt_by_hash(node);
        r.mgr.deploy(dep("other", 8301, "here")).await.unwrap();
        r.mgr
            .apply(&file(&[yaml("qwen", 8300, "here", "always_on")]))
            .await
            .unwrap();
        let other = yaml("else", 8302, "here", "on_demand");
        r.mgr.apply(&file(&[other])).await.unwrap();
        assert!(r.mgr.status(&n("qwen")).is_none());
        let stops = r.host.calls().iter().any(|c| c.starts_with("stop"));
        assert_eq!(stops, !node, "{:?}", r.host.calls());
    }
}

/// A node that died in the middle of a change: one of them runs, whichever its list says.
#[tokio::test]
async fn a_node_never_runs_two_that_write_to_one_folder() {
    for (mount, stops) in [
        (
            "{host_path: /w/d, container_path: /w, read_only: false}",
            true,
        ),
        (
            "{host_path: /w/d, container_path: /w, read_only: false, scratch: true}",
            false,
        ),
        (
            "{host_path: /w/d, container_path: /w, read_only: true}",
            false,
        ),
    ] {
        for beside in [false, true] {
            let r = rig();
            r.mgr.set_adopt_by_hash(true);
            r.mgr.set_beside(beside);
            r.host
                .add_container("left", "qwen", ContainerState::Running);
            r.host
                .set_container_label("left", LABEL_SPEC_HASH, "of another content");
            let mut d = dep("qwen", 8300, "here");
            let Settings::Vllm(s) = &mut d.settings else {
                panic!()
            };
            s.mounts = vec![serde_yaml::from_str(mount).unwrap()];
            r.mgr.deploy(d).await.unwrap();
            let stopped = r.host.calls().contains(&"stop left".to_owned());
            assert!(r.host.calls().iter().any(|c| c.starts_with("start")));
            assert_eq!(stopped, stops && !beside, "{mount} {beside}");
        }
    }
}

/// Whoever holds a lease on the old one holds it on the new one: else it would fall asleep under a call.
#[tokio::test]
async fn a_lease_goes_on_with_the_one_that_takes_over() {
    let m = Arc::new(rig().mgr);
    let d = dep("a", 8300, "here");
    let of = |id: &str| ManagedContainer {
        id: ContainerId(id.into()),
        deployment: d.name.clone(),
        name: String::new(),
        state: ContainerState::Running,
        labels: Default::default(),
        image: String::new(),
        port: Some(8300),
        port_ip: None,
        address: None,
    };
    m.take_over(d.clone(), &of("c-1"));
    let held = m.lease(&d.name);
    m.take_over(d.clone(), &of("c-2"));
    let st = m.status(&d.name).unwrap();
    assert_eq!((st.state, st.leases), (State::Ready, 1));
    drop(held);
    assert_eq!(m.status(&d.name).unwrap().leases, 0);
}
