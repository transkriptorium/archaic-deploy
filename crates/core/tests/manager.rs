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
    mgr: Manager,
}

fn rig() -> Rig {
    let host = Arc::new(FakeHost::new());
    host.set_gpus(vec![gpu(24000, vec![])]);
    let probe = Arc::new(FakeProbe::new());
    let clock = Arc::new(FakeClock::new(1000));
    let hosts: BTreeMap<HostName, Arc<dyn Host>> = BTreeMap::from([(
        HostName::try_new("here").unwrap(),
        host.clone() as Arc<dyn Host>,
    )]);
    let mgr = Manager::new(hosts, probe.clone(), clock.clone(), Timing::default());
    Rig {
        host,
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
    format!(
        "{{name: {name}, service: vllm, image: \"v/v:1\", settings: {{model: {MODEL}, max_model_len: 49152, \
         gpu_memory_utilization: 0.5}}, placement: {{host: {host}, gpu: 0, port: {port}, bind: 127.0.0.1}}, policy: {policy}}}"
    )
}

fn file(deployments: &[String]) -> DeploymentsFile {
    DeploymentsFile::from_yaml(&format!(
        "hosts:\n  here: {{kind: local}}\ndeployments:\n  - {}\n",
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
    r.host.set_logs(&["loading", "OOM while loading"]);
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
    assert!(
        why.contains("other/model") && why.contains("OOM while loading"),
        "{why}"
    );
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
async fn container_vanishing_marks_failed() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.host
        .set_container_state("c-qwen", ContainerState::Missing);
    r.mgr.reconcile().await;
    assert_eq!(state(&r, "qwen"), State::Failed);
}

#[tokio::test]
async fn exited_container_reason_has_the_exit_code() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "here")).await.unwrap();
    r.host.set_logs(&["Traceback"]);
    r.host
        .set_container_state("c-qwen", ContainerState::Exited { code: 137 });
    r.mgr.reconcile().await;
    let why = r.mgr.status(&n("qwen")).unwrap().last_failure.unwrap();
    assert!(why.contains("137") && why.contains("Traceback"), "{why}");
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
    assert!(matches!(
        r.mgr.stop(&n("qwen")).await,
        Err(ManagerError::BadState(..))
    ));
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
