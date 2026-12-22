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

fn starts(r: &Rig) -> usize {
    r.host
        .calls()
        .iter()
        .filter(|c| c.starts_with("start"))
        .count()
}

use std::time::Duration;

fn need(model: Option<&str>, ctx: Option<u32>) -> Need {
    Need {
        service: ServiceKind::Vllm,
        model: model.map(|m| ModelId::try_new(m).unwrap()),
        min_context: ctx.map(|c| MaxModelLen::try_new(c).unwrap()),
    }
}

const WAIT: Duration = Duration::from_secs(600);

/// `qwen` on demand, stopped by its idle timer: the next call may start it, unlike one that someone stopped.
async fn idle(r: &Rig) {
    let policy = "{kind: on_demand, idle_stop_minutes: 1}";
    r.mgr.deploy(dep("qwen", 8300, policy)).await.unwrap();
    up(r);
    for _ in 0..3 {
        r.mgr.reconcile().await;
    }
    r.clock.advance(60);
    r.mgr.reconcile().await;
    assert_eq!((st(r).state, st(r).held), (State::Stopped, false));
    r.probe.set(URL, Observed::default());
}

#[tokio::test(start_paused = true)]
async fn on_demand_stopped_is_startable_and_ensure_starts_it() {
    let r = rig();
    idle(&r).await;
    let want = need(Some(MODEL), Some(40000));
    assert_eq!(r.mgr.resolve(&want), Resolution::Startable(n("qwen")));
    up(&r);
    let e = r.mgr.ensure(&want, WAIT).await.unwrap();
    assert_eq!(e.url.as_str(), "http://127.0.0.1:8300/");
    assert_eq!(st(&r).state, State::Ready);
    assert_eq!(starts(&r), 2); // deploy, then ensure
}

#[tokio::test(start_paused = true)]
async fn ready_deployment_resolves_to_its_url() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    up(&r);
    r.mgr.ensure(&need(None, None), WAIT).await.unwrap();
    match r.mgr.resolve(&need(Some(MODEL), None)) {
        Resolution::Ready(e) => assert_eq!(e.url.as_str(), "http://127.0.0.1:8300/"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn wrong_model_names_the_candidate() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    let err = r
        .mgr
        .ensure(&need(Some("qwen3:32b"), None), WAIT)
        .await
        .unwrap_err();
    assert!(matches!(err, NeedError::Mismatch { .. }));
    let text = err.to_string();
    assert!(text.contains("qwen3:32b") && text.contains(MODEL), "{text}");
}

#[tokio::test]
async fn short_context_is_a_mismatch_with_reason() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    let err = r
        .mgr
        .ensure(&need(None, Some(65536)), WAIT)
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("49152") && text.contains("65536"), "{text}");
    assert_eq!(starts(&r), 1); // deploy only
}

#[tokio::test]
async fn nothing_deployed_is_no_deployment() {
    let r = rig();
    let n = need(Some(MODEL), None);
    assert_eq!(
        r.mgr.resolve(&n),
        Resolution::Unavailable(NeedError::NoDeployment(n.clone()))
    );
    assert!(
        r.mgr
            .ensure(&n, WAIT)
            .await
            .unwrap_err()
            .to_string()
            .contains(MODEL)
    );
}

#[tokio::test]
async fn always_on_not_ready_is_not_ready_with_state() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "always_on")).await.unwrap();
    // deploy starts an always_on one; it is not up yet.
    assert_eq!(
        r.mgr.resolve(&need(None, None)),
        Resolution::Unavailable(NeedError::NotReady {
            name: n("qwen"),
            state: State::Starting,
            reason: None
        })
    );
}

#[tokio::test(start_paused = true)]
async fn ensure_times_out() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    let err = r
        .mgr
        .ensure(&need(None, None), Duration::from_secs(30))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            NeedError::Timeout {
                state: State::Starting,
                ..
            }
        ),
        "{err:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn ensure_reports_failure_reason() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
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
    let err = r.mgr.ensure(&need(None, None), WAIT).await.unwrap_err();
    match err {
        NeedError::Failed { reason, .. } => assert!(!reason.is_empty()),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn ensure_touches_last_used() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    up(&r);
    r.clock.set(2000);
    r.mgr.ensure(&need(None, None), WAIT).await.unwrap();
    assert_eq!(st(&r).last_used, Some(2000));
}

#[tokio::test(start_paused = true)]
async fn ensure_leased_holds_the_model_up() {
    let r = rig();
    r.mgr
        .deploy(dep("qwen", 8300, "{kind: on_demand, idle_stop_minutes: 1}"))
        .await
        .unwrap();
    up(&r);
    let (_, lease) = r.mgr.ensure_leased(&need(None, None), WAIT).await.unwrap();
    r.clock.advance(3600);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
    drop(lease);
}

fn mismatching(r: &Rig) {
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
}

#[tokio::test(start_paused = true)]
async fn concurrent_ensures_start_once_and_both_succeed() {
    let r = rig();
    idle(&r).await;
    up(&r);
    let gate = Arc::new(tokio::sync::Notify::new());
    r.host.set_start_gate(Some(gate.clone()));
    let want = need(None, None);
    let release = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        gate.notify_one();
    };
    let (a, b, ()) = tokio::join!(
        r.mgr.ensure(&want, WAIT),
        r.mgr.ensure(&want, WAIT),
        release
    );
    assert_eq!(a.unwrap().name, n("qwen"));
    assert_eq!(b.unwrap().name, n("qwen"));
    assert_eq!(starts(&r), 2); // deploy, then one ensure
}

#[tokio::test(start_paused = true)]
async fn ready_beats_startable_and_in_progress_beats_startable() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    r.mgr.deploy(dep("other", 8301, "on_demand")).await.unwrap();
    r.mgr.stop(&n("other")).await.unwrap();
    // "other" sorts first and is startable, but "qwen" is already coming up.
    assert_eq!(
        r.mgr.resolve(&need(None, None)),
        Resolution::Unavailable(NeedError::NotReady {
            name: n("qwen"),
            state: State::Starting,
            reason: None
        })
    );
    up(&r);
    for _ in 0..3 {
        r.mgr.reconcile().await;
    }
    assert!(matches!(
        r.mgr.resolve(&need(None, None)),
        Resolution::Ready(e) if e.name == n("qwen")
    ));
}

#[tokio::test(start_paused = true)]
async fn failed_mismatch_is_reported_and_never_restarted() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "on_demand")).await.unwrap();
    mismatching(&r);
    let err = r.mgr.ensure(&need(None, None), WAIT).await.unwrap_err();
    assert!(matches!(err, NeedError::Failed { .. }), "{err:?}");
    let err = r.mgr.ensure(&need(None, None), WAIT).await.unwrap_err();
    assert!(matches!(err, NeedError::Mismatch { .. }), "{err:?}");
    assert!(err.to_string().contains("other/model"));
    assert_eq!(starts(&r), 1);
}

#[tokio::test(start_paused = true)]
async fn ensure_never_starts_a_gave_up_always_on() {
    let r = rig();
    r.mgr.deploy(dep("qwen", 8300, "always_on")).await.unwrap();
    mismatching(&r);
    r.mgr.reconcile().await;
    assert_eq!(r.mgr.status(&n("qwen")).unwrap().state, State::Failed);
    r.clock.advance(3600);
    let err = r.mgr.ensure(&need(None, None), WAIT).await.unwrap_err();
    assert!(matches!(err, NeedError::Mismatch { .. }), "{err:?}");
    assert_eq!(starts(&r), 1);
}

#[tokio::test(start_paused = true)]
async fn fit_refusal_is_an_error_not_a_wait() {
    let r = rig();
    idle(&r).await;
    r.host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 1000,
        holders: vec![],
    }]);
    let err = r.mgr.ensure(&need(None, None), WAIT).await.unwrap_err();
    assert!(matches!(err, NeedError::Manager(_)), "{err:?}");
    assert_eq!(st(&r).state, State::Failed);
    assert_eq!(starts(&r), 1);
}

#[tokio::test(start_paused = true)]
async fn ensure_leased_on_a_ready_one_holds_it_up() {
    let r = rig();
    r.mgr
        .deploy(dep("qwen", 8300, "{kind: on_demand, idle_stop_minutes: 1}"))
        .await
        .unwrap();
    up(&r);
    r.mgr.ensure(&need(None, None), WAIT).await.unwrap();
    let (res, lease) = r.mgr.resolve_leased(&need(None, None));
    assert!(matches!(res, Resolution::Ready(_)));
    r.clock.advance(3600);
    r.mgr.reconcile().await;
    assert_eq!(st(&r).state, State::Ready);
    drop(lease);
}

#[tokio::test(start_paused = true)]
async fn host_launch_failure_is_reported_to_every_caller_at_once() {
    let r = rig();
    idle(&r).await;
    r.host.set_down(true);
    let want = need(None, None);
    let t0 = tokio::time::Instant::now();
    let (a, b) = tokio::join!(r.mgr.ensure(&want, WAIT), r.mgr.ensure(&want, WAIT));
    for e in [a.unwrap_err(), b.unwrap_err()] {
        assert!(
            matches!(&e, NeedError::Failed { reason, .. } if reason.contains("down"))
                || matches!(&e, NeedError::Host(HostError::Unreachable(m)) if m == "down"),
            "{e:?}"
        );
    }
    assert!(t0.elapsed() < Duration::from_secs(60));
}
