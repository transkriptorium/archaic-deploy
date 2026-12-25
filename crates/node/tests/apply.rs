//! The node applies the control's phases from local state, through the paired
//! tunnel only, and keeps its services when the control is gone.

mod support;

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{
    Action, ApplyStep, ContainerId, ContainerState, Deployment, DeploymentName, Fail, HostName,
    LABEL_FLEET, LABEL_SPEC_HASH, ManagedContainer, PlanItem, State, StepOutcome, Timing,
    container_spec,
};
use archaic_deploy_fleet::wire::{Heartbeat, NodeApply, NodeEvent, Phase};
use archaic_deploy_fleet::{Limits, NodeConn, sse_events};
use archaic_deploy_node::{DESIRED_FILE, Desired, Kept, Node, NodeState, PolicyHost, RunCfg, run};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::{Stream, StreamExt};
use support::fake::{FakeClock, FakeHost, SwitchProbe};
use support::{control, paired_state, temp_dir};

const DIGEST: &str = "a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";
const WAIT: Duration = Duration::from_secs(10);

fn n(s: &str) -> DeploymentName {
    DeploymentName::try_new(s).unwrap()
}

fn node1() -> HostName {
    HostName::try_new("node1").unwrap()
}

/// A CPU service on node1, `always_on` or `on_demand` idle after one minute.
fn dep(name: &str, port: u16, on_demand: bool) -> Deployment {
    let policy = if on_demand {
        serde_json::json!({"kind": "on_demand", "idle_stop_minutes": 1})
    } else {
        serde_json::json!("always_on")
    };
    serde_json::from_value(serde_json::json!({
        "name": name,
        "service": "kraken",
        "image": format!("reg.test/archaic/deploy-kraken@sha256:{DIGEST}"),
        "settings": {"gpu_memory_mib": 0},
        "placement": {"host": "node1", "gpu": 0, "port": port, "bind": "127.0.0.1", "cpu_only": true},
        "policy": policy,
    }))
    .unwrap()
}

/// A running container as this node started it from `d`.
fn running(d: &Deployment, id: &str, fleet: &str) -> ManagedContainer {
    let spec = container_spec(d, Some(fleet)).unwrap();
    ManagedContainer {
        id: ContainerId(id.into()),
        deployment: d.name.clone(),
        name: spec.name,
        state: ContainerState::Running,
        labels: spec.labels.into_iter().collect(),
        image: spec.image,
        port: Some(d.placement.port.into_inner()),
        port_ip: None,
        address: None,
    }
}

fn item(d: &str, action: Action, container: Option<&str>) -> PlanItem {
    let to = (action != Action::Delete).then(|| dep(d, 8300, false).placement);
    PlanItem {
        name: n(d),
        action,
        host: node1(),
        from: None,
        to,
        container: container.map(|c| ContainerId(c.into())),
        leases: Some(0),
        reason: String::new(),
        interrupts: None,
    }
}

fn apply(phase: Phase, items: Vec<PlanItem>, deployments: Vec<Deployment>) -> NodeApply {
    NodeApply {
        plan_id: "p1".into(),
        plan_hash: "h".into(),
        actor: "admin".into(),
        phase,
        items,
        deployments,
        allow_moves: false,
        force_leases: false,
        proceed_without: Default::default(),
    }
}

type Events = Pin<Box<dyn Stream<Item = NodeEvent> + Send>>;

struct Rig {
    fake: FakeHost,
    probe: SwitchProbe,
    clock: FakeClock,
    dir: PathBuf,
    rw: PathBuf,
    node: tokio::task::JoinHandle<()>,
}

/// Long enough for what must happen meanwhile, also on a busy machine, in the one test that waits for it.
fn pull_timeout(rig: &str) -> Duration {
    Duration::from_secs(if rig == "apply-stall" { 6 } else { 1 })
}

/// A paired node over `fake`, with `prep` run on its state dir first.
/// `reachable: false` pairs it with a control that is no longer listening.
async fn rig(
    name: &str,
    fake: FakeHost,
    reachable: bool,
    prep: impl FnOnce(&Path),
) -> (
    Rig,
    Option<support::Control>,
    archaic_deploy_fleet::Identity,
) {
    let c = control().await;
    let dir = temp_dir(name);
    let me = paired_state(&dir, &c);
    let rw = dir.join("rw");
    std::fs::create_dir_all(&rw).unwrap();
    let rw = rw.canonicalize().unwrap();
    prep(&dir);
    let policy = AgentPolicy::for_node("reg.test", vec![], vec![rw.clone()]).unwrap();
    let host = Arc::new(PolicyHost::new(fake.clone(), policy, "fleet-a".into()).unwrap());
    let mut cfg = RunCfg::new(NodeState::load(&dir).unwrap());
    cfg.heartbeat = Duration::from_millis(50);
    cfg.backoff_min = Duration::from_millis(50);
    cfg.backoff_max = Duration::from_millis(100);
    cfg.tick = Duration::from_millis(20);
    // the tries before a stop have five of these: long enough for a busy machine in the one test that needs them
    cfg.poll = Duration::from_millis(if name == "apply-slow" { 400 } else { 10 });
    cfg.pull_timeout = pull_timeout(name);
    cfg.timing = Timing {
        start_timeout_secs: 3,
        restart_delay_secs: 0,
        ..Timing::default()
    };
    let (probe, clock) = (SwitchProbe::up(), FakeClock::new(1_000));
    let node = tokio::spawn(run(
        cfg,
        host,
        Arc::new(probe.clone()),
        Arc::new(clock.clone()),
    ));
    let rig = Rig {
        fake,
        probe,
        clock,
        dir,
        rw,
        node,
    };
    (rig, reachable.then_some(c), me)
}

async fn connect(c: &support::Control, me: &archaic_deploy_fleet::Identity) -> (NodeConn, Events) {
    let conn = c.node_conn(me, &Limits::default()).await;
    let res = conn
        .send(Request::get("/node/v1/events").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let evs = sse_events(res.into_body(), 1 << 20).map(|e| e.unwrap());
    (conn, Box::pin(evs))
}

async fn send(conn: &NodeConn, method: &str, path: &str, body: serde_json::Value) -> StatusCode {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    conn.send(req).await.unwrap().status()
}

async fn put_desired(conn: &NodeConn, a: &NodeApply) -> StatusCode {
    send(
        conn,
        "PUT",
        "/node/v1/desired",
        serde_json::to_value(a).unwrap(),
    )
    .await
}

/// Apply steps, Progress left out, until `last` names a final one.
async fn steps_until(evs: &mut Events, last: impl Fn(&ApplyStep) -> bool) -> Vec<ApplyStep> {
    let mut out = vec![];
    tokio::time::timeout(WAIT, async {
        while let Some(ev) = evs.next().await {
            if let NodeEvent::Apply(a) = ev
                && !matches!(a.step.outcome, StepOutcome::Progress { .. })
            {
                let done = last(&a.step);
                out.push(a.step);
                if done {
                    return;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no final step in {out:?}"));
    out
}

/// The first heartbeat that satisfies `ok`.
async fn beat_where(evs: &mut Events, ok: impl Fn(&Heartbeat) -> bool) -> Heartbeat {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(NodeEvent::Heartbeat(hb)) = evs.next().await
                && ok(&hb)
            {
                return hb;
            }
        }
    })
    .await
    .expect("no such heartbeat")
}

fn state_of(hb: &Heartbeat, name: &str) -> Option<(State, u32)> {
    hb.statuses
        .iter()
        .find(|s| s.name.as_ref() as &str == name)
        .map(|s| (s.state, s.leases))
}

async fn eventually(what: &str, ok: impl Fn() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never: {what}"));
}

fn write_desired(dir: &Path, deployments: Vec<Deployment>) {
    let d = Desired {
        plan_id: Some("p0".into()),
        deployments,
    };
    std::fs::write(dir.join(DESIRED_FILE), serde_json::to_vec(&d).unwrap()).unwrap();
}

fn done(r: Rig) {
    r.node.abort();
    let _ = std::fs::remove_dir_all(r.dir);
}

#[tokio::test]
async fn start_phase_pulls_then_starts_and_reports() {
    let (r, c, me) = rig("apply-start", FakeHost::default(), true, |_| {}).await;
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let d = dep("kraken", 8300, false);
    let a = apply(
        Phase::Start,
        vec![item("kraken", Action::Create, None)],
        vec![d.clone()],
    );
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    let steps = steps_until(&mut evs, |s| s.outcome == StepOutcome::Ready).await;
    let outcomes: Vec<_> = steps.iter().map(|s| s.outcome.clone()).collect();
    assert_eq!(outcomes, [StepOutcome::Started, StepOutcome::Ready]);
    assert_eq!(steps[0].action, Action::Create);
    assert_eq!(
        r.fake.calls(),
        [
            format!("pull {}", d.image),
            "start archaic-deploy-kraken".into()
        ]
    );
    // The node now holds the set: its Manager reports it, desired.json keeps it.
    let hb = beat_where(&mut evs, |hb| hb.desired_plan.as_deref() == Some("p1")).await;
    assert!(state_of(&hb, "kraken").is_some());
    let kept: Desired =
        serde_json::from_slice(&std::fs::read(r.dir.join(DESIRED_FILE)).unwrap()).unwrap();
    assert_eq!(kept.deployments, [d]);
    assert_eq!(r.fake.calls().len(), 2, "adopted, not restarted");
    done(r);
}

#[tokio::test]
async fn stop_phase_only_stops() {
    let fake = FakeHost::default();
    fake.add(running(&dep("old", 8301, false), "c-old", "fleet-a"));
    fake.add(running(&dep("moved", 8302, false), "c-moved", "fleet-a"));
    let (r, c, me) = rig("apply-stop", fake, true, |_| {}).await;
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    // A move's source: its target is node2, this node only stops it.
    let mut moved = item("moved", Action::Move, Some("c-moved"));
    moved.host = HostName::try_new("node2").unwrap();
    moved.from = Some(dep("moved", 8302, false).placement);
    let a = apply(
        Phase::Stop,
        vec![item("old", Action::Delete, Some("c-old")), moved],
        vec![],
    );
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    let mut steps = vec![];
    while steps.len() < 2 {
        steps.extend(steps_until(&mut evs, |s| s.outcome == StepOutcome::Stopped).await);
    }
    let got: Vec<_> = steps
        .iter()
        .map(|s| (s.name.to_string(), s.action))
        .collect();
    assert!(got.contains(&("old".into(), Action::Delete)), "{got:?}");
    assert!(got.contains(&("moved".into(), Action::Move)), "{got:?}");
    let mut calls = r.fake.calls();
    calls.sort();
    assert_eq!(calls, ["stop c-moved", "stop c-old"]);
    done(r);
}

/// As a control does: asked again while an earlier phase still ends.
async fn put_when_free(conn: &NodeConn, a: &NodeApply) -> StatusCode {
    for _ in 0..200 {
        let s = put_desired(conn, a).await;
        if s != StatusCode::CONFLICT {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    StatusCode::CONFLICT
}

/// The control sends the stop alone when the successor was started by an earlier plan.
#[tokio::test]
async fn stop_phase_waits_for_what_the_node_keeps() {
    let fake = FakeHost::default();
    let new = dep("new", 8300, false);
    fake.add(running(&new, "c-new", "fleet-a"));
    fake.add(running(&dep("old", 8301, false), "c-old", "fleet-a"));
    fake.add(running(&dep("older", 8302, false), "c-older", "fleet-a"));
    let (r, c, me) = rig("apply-kept", fake, true, |_| {}).await;
    r.probe.up.store(false, Ordering::SeqCst);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let stop = || {
        apply(
            Phase::Stop,
            vec![item("old", Action::Delete, Some("c-old"))],
            vec![new.clone()],
        )
    };
    assert_eq!(put_desired(&conn, &stop()).await, StatusCode::ACCEPTED);
    let last = steps_until(&mut evs, |s| s.name == n("old"))
        .await
        .pop()
        .unwrap();
    match last.outcome {
        StepOutcome::Failed(Fail::NotStarted(why)) => assert!(why.contains("new"), "{why}"),
        o => panic!("{o:?}"),
    }
    assert!(
        !r.fake.calls().iter().any(|c| c == "stop c-old"),
        "{:?}",
        r.fake.calls()
    );
    // named, it holds up nothing
    let mut past = stop();
    past.proceed_without = [n("new")].into();
    past.items = vec![item("older", Action::Delete, Some("c-older"))];
    let status = put_when_free(&conn, &past).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    steps_until(&mut evs, |s| {
        s.name == n("older") && s.outcome == StepOutcome::Stopped
    })
    .await;
    // it answers: the same phase again stops the old one
    r.probe.up.store(true, Ordering::SeqCst);
    let status = put_when_free(&conn, &stop()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    steps_until(&mut evs, |s| s.outcome == StepOutcome::Stopped).await;
    assert!(r.fake.calls().iter().any(|c| c == "stop c-old"));
    done(r);
}

/// A stop can wait for many minutes: a call that needs an on-demand service must still be able to wake it.
#[tokio::test]
async fn an_on_demand_service_can_be_woken_while_a_stop_waits() {
    let fake = FakeHost::default();
    let new = dep("new", 8300, false);
    let sleeper = dep("sleeper", 8302, true);
    fake.add(running(&new, "c-new", "fleet-a"));
    fake.add(running(&dep("old", 8301, false), "c-old", "fleet-a"));
    let set = vec![new.clone(), dep("old", 8301, false), sleeper.clone()];
    let (r, c, me) = rig("apply-wake", fake, true, |dir| write_desired(dir, set)).await;
    r.probe.up.store(false, Ordering::SeqCst);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let stop = apply(
        Phase::Stop,
        vec![item("old", Action::Delete, Some("c-old"))],
        vec![new, sleeper],
    );
    assert_eq!(put_desired(&conn, &stop).await, StatusCode::ACCEPTED);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let wake = send(
        &conn,
        "POST",
        "/node/v1/deployments/sleeper/start",
        serde_json::json!({}),
    );
    assert_eq!(wake.await, StatusCode::OK);
    assert!(
        r.fake
            .calls()
            .contains(&"start archaic-deploy-sleeper".into())
    );
    // what would change the node's own state still has to wait
    let unpair = send(&conn, "POST", "/node/v1/unpair", serde_json::json!({}));
    assert_eq!(unpair.await, StatusCode::CONFLICT);
    assert_eq!(put_desired(&conn, &stop).await, StatusCode::CONFLICT);
    r.probe.up.store(true, Ordering::SeqCst);
    let last = steps_until(&mut evs, |s| s.name == n("old")).await.pop();
    assert_eq!(last.unwrap().outcome, StepOutcome::Stopped);
    done(r);
}

/// After the wait it is looked at once more; one answer that does not come is not a dead service.
#[tokio::test]
async fn one_slow_answer_after_the_wait_does_not_fail_a_stop() {
    let fake = FakeHost::default();
    let new = dep("new", 8300, false);
    fake.add(running(&new, "c-new", "fleet-a"));
    fake.add(running(&dep("old", 8301, false), "c-old", "fleet-a"));
    let (r, c, me) = rig("apply-slow", fake, true, |_| {}).await;
    // the last two after the node held still and found it well
    r.probe
        .next
        .lock()
        .unwrap()
        .extend([true, true, false, false]);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let stop = apply(
        Phase::Stop,
        vec![item("old", Action::Delete, Some("c-old"))],
        vec![new],
    );
    assert_eq!(put_desired(&conn, &stop).await, StatusCode::ACCEPTED);
    let last = steps_until(&mut evs, |s| s.name == n("old")).await.pop();
    assert_eq!(last.unwrap().outcome, StepOutcome::Stopped);
    done(r);
}

/// The control saw the move's target ready; who takes over from the other, nobody knows.
#[tokio::test]
async fn a_moves_source_does_not_wait_for_a_deletion_in_the_same_phase() {
    let fake = FakeHost::default();
    let dead = dep("dead", 8300, false);
    fake.add(running(&dead, "c-dead", "fleet-a"));
    fake.add(running(&dep("moved", 8302, false), "c-moved", "fleet-a"));
    fake.add(running(&dep("old", 8301, false), "c-old", "fleet-a"));
    let (r, c, me) = rig("apply-mixed", fake, true, |_| {}).await;
    r.probe.up.store(false, Ordering::SeqCst);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let mut moved = item("moved", Action::Move, Some("c-moved"));
    moved.host = HostName::try_new("node2").unwrap();
    moved.from = Some(dep("moved", 8302, false).placement);
    let old = item("old", Action::Delete, Some("c-old"));
    let a = apply(Phase::Stop, vec![old, moved], vec![dead]);
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    let steps = steps_until(&mut evs, |s| s.name == n("old")).await;
    let of = |name: &str| steps.iter().find(|s| s.name == n(name)).unwrap();
    assert_eq!(of("moved").outcome, StepOutcome::Stopped);
    assert_eq!(of("moved").action, Action::Move);
    assert!(matches!(
        of("old").outcome,
        StepOutcome::Failed(Fail::NotStarted(_))
    ));
    assert_eq!(r.fake.calls(), ["stop c-moved"]);
    // what is gone is forgotten, and what stayed is not
    let kept = || -> Desired {
        serde_json::from_slice(&std::fs::read(r.dir.join(DESIRED_FILE)).unwrap()).unwrap()
    };
    eventually("the set is written", || r.dir.join(DESIRED_FILE).exists()).await;
    assert!(kept().deployments.iter().all(|d| d.name != n("moved")));
    done(r);
}

/// Nothing brings back what somebody stopped, so waiting for it would last until the time is over.
#[tokio::test]
async fn a_wait_ends_when_somebody_stops_what_it_waits_for() {
    let fake = FakeHost::default();
    let new = dep("new", 8300, false);
    fake.add(running(&new, "c-new", "fleet-a"));
    fake.add(running(&dep("old", 8301, false), "c-old", "fleet-a"));
    let set = vec![new.clone(), dep("old", 8301, false)];
    let (r, c, me) = rig("apply-held", fake, true, |dir| write_desired(dir, set)).await;
    r.probe.up.store(false, Ordering::SeqCst);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let stop = apply(
        Phase::Stop,
        vec![item("old", Action::Delete, Some("c-old"))],
        vec![new],
    );
    assert_eq!(put_desired(&conn, &stop).await, StatusCode::ACCEPTED);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let by_hand = send(
        &conn,
        "POST",
        "/node/v1/deployments/new/stop",
        serde_json::json!({}),
    );
    assert_eq!(by_hand.await, StatusCode::OK);
    let last = steps_until(&mut evs, |s| s.name == n("old"))
        .await
        .pop()
        .unwrap();
    // the reason says that it did not wait to the end: then it would be that the container is not there
    match last.outcome {
        StepOutcome::Failed(Fail::NotStarted(why)) => {
            assert!(why.contains("stopped by someone"), "{why}")
        }
        o => panic!("{o:?}"),
    }
    done(r);
}

/// A service that answers every second time: the node lets go and takes hold, and pauses each time.
#[tokio::test]
async fn a_wavering_service_is_not_asked_without_a_pause() {
    let fake = FakeHost::default();
    let new = dep("new", 8300, false);
    fake.add(running(&new, "c-new", "fleet-a"));
    fake.add(running(&dep("old", 8301, false), "c-old", "fleet-a"));
    let (r, c, me) = rig("apply-waver", fake, true, |_| {}).await;
    r.probe
        .next
        .lock()
        .unwrap()
        .extend([true, false].into_iter().cycle().take(100_000));
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let stop = apply(
        Phase::Stop,
        vec![item("old", Action::Delete, Some("c-old"))],
        vec![new],
    );
    assert_eq!(put_desired(&conn, &stop).await, StatusCode::ACCEPTED);
    steps_until(&mut evs, |s| s.name == n("old")).await;
    // 3 s, a pause of 10 ms and two questions each time
    let asked = r.probe.asked.load(Ordering::SeqCst);
    assert!(asked < 700, "{asked}");
    done(r);
}

/// The control saw the target ready on another machine: nothing here is asked.
#[tokio::test]
async fn a_moves_source_stops_though_something_else_here_is_dead() {
    let fake = FakeHost::default();
    let dead = dep("dead", 8300, false);
    fake.add(running(&dead, "c-dead", "fleet-a"));
    fake.add(running(&dep("moved", 8302, false), "c-moved", "fleet-a"));
    let (r, c, me) = rig("apply-moved", fake, true, |_| {}).await;
    r.probe.up.store(false, Ordering::SeqCst);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let mut moved = item("moved", Action::Move, Some("c-moved"));
    moved.host = HostName::try_new("node2").unwrap();
    moved.from = Some(dep("moved", 8302, false).placement);
    let a = apply(Phase::Stop, vec![moved], vec![dead]);
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    let last = steps_until(&mut evs, |s| s.name == n("moved")).await.pop();
    assert_eq!(last.unwrap().outcome, StepOutcome::Stopped);
    done(r);
}

/// What the node keeps has just crashed: the wait before a stop must not keep it from coming back.
#[tokio::test]
async fn a_crash_is_repaired_while_a_stop_waits() {
    let fake = FakeHost::default();
    let new = dep("new", 8300, false);
    fake.add(running(&new, "c-new", "fleet-a"));
    fake.add(running(&dep("old", 8301, false), "c-old", "fleet-a"));
    let (r, c, me) = rig("apply-crash", fake, true, |dir| {
        write_desired(dir, vec![dep("new", 8300, false), dep("old", 8301, false)])
    })
    .await;
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    beat_where(&mut evs, |hb| {
        matches!(state_of(hb, "new"), Some((State::Ready, _)))
    })
    .await;
    // it stops answering, the stop begins to wait, and only then its container dies
    r.probe.up.store(false, Ordering::SeqCst);
    let stop = apply(
        Phase::Stop,
        vec![item("old", Action::Delete, Some("c-old"))],
        vec![new],
    );
    assert_eq!(put_desired(&conn, &stop).await, StatusCode::ACCEPTED);
    tokio::time::sleep(Duration::from_millis(100)).await;
    r.fake
        .set_state("c-new", ContainerState::Exited { code: 1 });
    r.probe.up.store(true, Ordering::SeqCst);
    let last = steps_until(&mut evs, |s| s.name == n("old"))
        .await
        .pop()
        .unwrap();
    assert_eq!(last.outcome, StepOutcome::Stopped, "{:?}", r.fake.calls());
    let calls = r.fake.calls();
    let at = |w: &str| {
        calls
            .iter()
            .position(|c| c == w)
            .unwrap_or_else(|| panic!("{w}: {calls:?}"))
    };
    assert!(
        at("start archaic-deploy-new") < at("stop c-old"),
        "{calls:?}"
    );
    done(r);
}

#[tokio::test]
async fn whole_desired_set_is_refused_if_one_spec_fails_policy() {
    let (r, c, me) = rig("apply-refuse", FakeHost::default(), true, |_| {}).await;
    let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
    // The good one asks for its writable dir; the bad one is not pinned.
    let mut good = dep("good", 8300, false);
    let archaic_deploy_core::Settings::Service(s) = &mut good.settings else {
        unreachable!()
    };
    s.mounts.push(archaic_deploy_core::Mount {
        host_path: r.rw.join("good").to_string_lossy().into_owned(),
        container_path: "/work".into(),
        read_only: false,
        scratch: false,
    });
    let mut bad = dep("bad", 8301, false);
    bad.image = archaic_deploy_core::ImageRef::try_new("reg.test/archaic/deploy-kraken:1").unwrap();
    let a = apply(
        Phase::Start,
        vec![
            item("good", Action::Create, None),
            item("bad", Action::Create, None),
        ],
        vec![good, bad],
    );
    assert_eq!(
        put_desired(&conn, &a).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    assert!(
        !r.rw.join("good").exists(),
        "a refusal leaves no dir behind"
    );
    assert!(!r.dir.join(DESIRED_FILE).exists());
    done(r);
}

#[tokio::test]
async fn item_naming_a_foreign_container_is_refused() {
    let fake = FakeHost::default();
    fake.add(running(&dep("theirs", 8301, false), "c-theirs", "fleet-b"));
    let (r, c, me) = rig("apply-foreign", fake, true, |_| {}).await;
    let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
    let stop = apply(
        Phase::Stop,
        vec![item("theirs", Action::Delete, Some("c-theirs"))],
        vec![],
    );
    assert_eq!(
        put_desired(&conn, &stop).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // An update that would stop it first, and an id nobody has.
    let d = dep("theirs", 8301, false);
    for id in ["c-theirs", "c-nowhere"] {
        let up = apply(
            Phase::Start,
            vec![item("theirs", Action::Update, Some(id))],
            vec![d.clone()],
        );
        assert_eq!(
            put_desired(&conn, &up).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    // A stop in the start phase, and a deployment placed elsewhere.
    let mut far = dep("far", 8302, false);
    far.placement.host = HostName::try_new("node2").unwrap();
    for a in [
        apply(
            Phase::Start,
            vec![item("x", Action::Delete, Some("c-theirs"))],
            vec![],
        ),
        apply(Phase::Start, vec![], vec![far]),
    ] {
        assert_eq!(
            put_desired(&conn, &a).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    done(r);
}

#[tokio::test]
async fn restart_adopts_without_restarting() {
    let d = dep("kraken", 8300, false);
    let fake = FakeHost::default();
    fake.add(running(&d, "c-kraken", "fleet-a"));
    let (r, c, me) = rig("apply-adopt", fake, true, |dir| {
        write_desired(dir, vec![d.clone()])
    })
    .await;
    let (_conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let hb = beat_where(&mut evs, |hb| {
        state_of(hb, "kraken").is_some_and(|(s, _)| s == State::Ready)
    })
    .await;
    assert_eq!(hb.desired_plan.as_deref(), Some("p0"));
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    done(r);
}

#[tokio::test]
async fn control_unreachable_keeps_services_and_restarts_a_crash() {
    let d = dep("kraken", 8300, false);
    let fake = FakeHost::default();
    fake.add(running(&d, "c-kraken", "fleet-a"));
    let (r, c, _) = rig("apply-alone", fake, false, |dir| {
        write_desired(dir, vec![d.clone()])
    })
    .await;
    assert!(c.is_none(), "no control listens");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        r.fake.calls().is_empty(),
        "kept as it runs: {:?}",
        r.fake.calls()
    );
    r.fake
        .set_state("c-kraken", ContainerState::Exited { code: 1 });
    eventually("the crashed service restarts", || {
        r.fake
            .calls()
            .contains(&"start archaic-deploy-kraken".to_string())
    })
    .await;
    assert!(!r.fake.calls().iter().any(|c| c.starts_with("stop")));
    done(r);
}

#[tokio::test]
async fn leases_hold_off_idle_stop_and_drop_on_disconnect() {
    let d = dep("kraken", 8300, true);
    let fake = FakeHost::default();
    fake.add(running(&d, "c-kraken", "fleet-a"));
    let (r, c, me) = rig("apply-leases", fake, true, |dir| {
        write_desired(dir, vec![d.clone()])
    })
    .await;
    let c = c.unwrap();
    let (conn, mut evs) = connect(&c, &me).await;
    let leases = serde_json::json!({"kraken": 2});
    assert_eq!(
        send(&conn, "PUT", "/node/v1/leases", leases).await,
        StatusCode::NO_CONTENT
    );
    beat_where(&mut evs, |hb| {
        state_of(hb, "kraken") == Some((State::Ready, 2))
    })
    .await;
    r.clock.advance(600);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(r.fake.calls().is_empty(), "held: {:?}", r.fake.calls());
    // The control goes away; the node dials again with no leases held.
    drop((conn, evs));
    let (_conn, mut evs) = connect(&c, &me).await;
    beat_where(&mut evs, |hb| {
        state_of(hb, "kraken") == Some((State::Ready, 0))
    })
    .await;
    r.clock.advance(600);
    eventually("idle-stop once the leases are gone", || {
        r.fake.calls() == ["stop c-kraken"]
    })
    .await;
    done(r);
}

#[tokio::test]
async fn second_desired_while_one_runs_gets_409() {
    let (r, c, me) = rig("apply-busy", FakeHost::default(), true, |_| {}).await;
    r.probe.up.store(false, Ordering::SeqCst);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let d = dep("kraken", 8300, false);
    let a = apply(
        Phase::Start,
        vec![item("kraken", Action::Create, None)],
        vec![d],
    );
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    steps_until(&mut evs, |s| s.outcome == StepOutcome::Started).await;
    assert_eq!(put_desired(&conn, &a).await, StatusCode::CONFLICT);
    let path = "/node/v1/deployments/kraken/stop";
    assert_eq!(
        send(&conn, "POST", path, serde_json::json!(null)).await,
        StatusCode::CONFLICT
    );
    // Once ready, the phase ends and the node takes work again.
    r.probe.up.store(true, Ordering::SeqCst);
    steps_until(&mut evs, |s| s.outcome == StepOutcome::Ready).await;
    let mut code = StatusCode::CONFLICT;
    for _ in 0..100 {
        code = send(&conn, "POST", path, serde_json::json!(null)).await;
        if code != StatusCode::CONFLICT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(code, StatusCode::OK);
    done(r);
}

fn at(name: &str) -> String {
    format!("/node/v1/deployments/{name}")
}

async fn forget(conn: &NodeConn, name: &str) -> StatusCode {
    send(conn, "DELETE", &at(name), serde_json::json!(null)).await
}

fn names(dir: &Path) -> Vec<String> {
    let all = std::fs::read(dir.join(DESIRED_FILE)).unwrap();
    let all: Desired = serde_json::from_slice(&all).unwrap();
    all.deployments.iter().map(|d| d.name.to_string()).collect()
}

/// No plan can take such a service away: a stop names a container, and it has none.
#[tokio::test]
async fn a_service_without_a_container_can_be_forgotten() {
    let (kraken, lazy) = (dep("kraken", 8300, false), dep("lazy", 8301, true));
    let fake = FakeHost::default();
    fake.add(running(&kraken, "c-kraken", "fleet-a"));
    let (r, c, me) = rig("forget", fake, true, |dir| {
        write_desired(dir, vec![kraken.clone(), lazy])
    })
    .await;
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    beat_where(&mut evs, |hb| state_of(hb, "lazy").is_some()).await;
    assert_eq!(forget(&conn, "nobody").await, StatusCode::NOT_FOUND);
    assert_eq!(forget(&conn, "lazy").await, StatusCode::NO_CONTENT);
    let hb = beat_where(&mut evs, |hb| state_of(hb, "lazy").is_none()).await;
    assert!(state_of(&hb, "kraken").is_some());
    // after a start of the node as well
    assert_eq!(names(&r.dir), ["kraken"]);
    assert_eq!(forget(&conn, "lazy").await, StatusCode::NOT_FOUND);
    // its port is free again
    let next = dep("next", 8301, false);
    let a = apply(
        Phase::Start,
        vec![item("next", Action::Create, None)],
        vec![kraken, next],
    );
    assert_eq!(put_when_free(&conn, &a).await, StatusCode::ACCEPTED);
    steps_until(&mut evs, |s| s.outcome == StepOutcome::Ready).await;
    let calls = r.fake.calls();
    let acts = calls.iter().filter(|c| !c.starts_with("pull "));
    assert_eq!(acts.collect::<Vec<_>>(), ["start archaic-deploy-next"]);
    done(r);
}

/// A node by itself, with one service that rests.
async fn resting(name: &str) -> (Arc<Node>, PathBuf) {
    alone(name, FakeHost::default()).await
}

async fn alone(name: &str, fake: FakeHost) -> (Arc<Node>, PathBuf) {
    let dir = temp_dir(name);
    std::fs::create_dir_all(&dir).unwrap();
    write_desired(&dir, vec![dep("lazy", 8301, true)]);
    let policy = AgentPolicy::for_node("reg.test", vec![], vec![]).unwrap();
    let host = PolicyHost::new(fake, policy, "fleet-a".into()).unwrap();
    let node = Node::load(
        Arc::new(host),
        node1(),
        "fleet-a".into(),
        dir.clone(),
        Arc::new(SwitchProbe::up()),
        Arc::new(FakeClock::new(1_000)),
        Timing::default(),
        Duration::from_millis(10),
        WAIT,
        WAIT,
    )
    .await;
    (Arc::new(node), dir)
}

/// The control hangs up in the middle: the node brings it to its end.
#[tokio::test]
async fn a_caller_that_leaves_does_not_leave_a_service_half_forgotten() {
    let (node, dir) = resting("forget-left").await;
    let lazy = n("lazy");
    let mut call = Box::pin(node.forget(&lazy));
    // begun, and dropped at its first wait
    assert!(futures_util::poll!(call.as_mut()).is_pending());
    drop(call);
    eventually("it is gone everywhere", || {
        node.manager().status(&lazy).is_none() && names(&dir).is_empty()
    })
    .await;
    let again = node.forget(&lazy).await;
    assert!(matches!(again, Err(Kept::Unknown)), "{again:?}");
    let _ = std::fs::remove_dir_all(dir);
}

/// The control hangs up while Docker is at work. It goes through all the same, and who asks meanwhile hears that something goes on.
#[tokio::test]
async fn a_start_and_a_stop_go_through_without_their_caller() {
    let (fake, lazy) = (FakeHost::default(), n("lazy"));
    let (node, dir) = alone("start-left", fake.clone()).await;
    let waits = |k: usize| {
        let all = fake.calls();
        all.iter().filter(|c| *c == "waits").count() == k
    };
    fake.slow(true);
    let call = tokio::spawn({
        let (node, lazy) = (node.clone(), lazy.clone());
        async move { node.start(&lazy).await }
    });
    eventually("Docker is asked", || waits(1)).await;
    assert!(node.start(&lazy).await.is_none());
    // dropped where it waits
    call.abort();
    assert!(call.await.is_err());
    fake.slow(false);
    let runs = || node.manager().status_of(&lazy).unwrap().1.is_some();
    eventually("it runs, and the node knows it", || {
        fake.containers().len() == 1 && runs()
    })
    .await;

    fake.slow(true);
    let call = tokio::spawn({
        let (node, lazy) = (node.clone(), lazy.clone());
        async move { node.stop(&lazy).await }
    });
    eventually("Docker is asked again", || waits(2)).await;
    call.abort();
    assert!(call.await.is_err());
    fake.slow(false);
    eventually("it is gone", || fake.containers().is_empty()).await;
    let stopped = || {
        let s = node.manager().status(&lazy).unwrap();
        s.held && s.state == State::Stopped
    };
    eventually("it is stopped for good", stopped).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn what_cannot_be_written_is_not_forgotten() {
    let (node, dir) = resting("forget-disk").await;
    // the file is written beside its place first
    std::fs::create_dir_all(dir.join(format!("{DESIRED_FILE}.tmp/in-the-way"))).unwrap();
    let said = node.forget(&n("lazy")).await;
    assert!(matches!(said, Err(Kept::NotWritten(_))), "{said:?}");
    assert!(node.manager().status(&n("lazy")).is_some());
    assert_eq!(names(&dir), ["lazy"]);
    std::fs::remove_dir_all(dir.join(format!("{DESIRED_FILE}.tmp"))).unwrap();
    node.forget(&n("lazy")).await.unwrap();
    assert!(names(&dir).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_service_with_a_container_is_not_forgotten() {
    let (kraken, dead) = (dep("kraken", 8300, false), dep("dead", 8301, true));
    let fake = FakeHost::default();
    fake.add(running(&kraken, "c-kraken", "fleet-a"));
    fake.add(ManagedContainer {
        state: ContainerState::Exited { code: 1 },
        ..running(&dead, "c-dead", "fleet-a")
    });
    let (r, c, me) = rig("forget-not", fake, true, |dir| {
        write_desired(dir, vec![kraken, dead])
    })
    .await;
    let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
    for name in ["kraken", "dead"] {
        assert_eq!(forget(&conn, name).await, StatusCode::CONFLICT, "{name}");
    }
    assert_eq!(names(&r.dir), ["kraken", "dead"]);
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());

    assert_eq!(r.fake.containers().len(), 2);
    done(r);
}

#[tokio::test]
async fn nothing_is_forgotten_while_a_phase_runs() {
    let lazy = dep("lazy", 8301, true);
    let (r, c, me) = rig("forget-busy", FakeHost::default(), true, |dir| {
        write_desired(dir, vec![lazy.clone()])
    })
    .await;
    r.probe.up.store(false, Ordering::SeqCst);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let a = apply(
        Phase::Start,
        vec![item("kraken", Action::Create, None)],
        vec![lazy, dep("kraken", 8300, false)],
    );
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    steps_until(&mut evs, |s| s.outcome == StepOutcome::Started).await;
    assert_eq!(forget(&conn, "lazy").await, StatusCode::CONFLICT);
    done(r);
}

#[tokio::test]
async fn an_on_demand_start_during_a_reconcile_succeeds() {
    let (slow, lazy) = (dep("slow", 8300, false), dep("lazy", 8301, true));
    let fake = FakeHost::default();
    fake.add(running(&slow, "c-slow", "fleet-a"));
    let (r, c, me) = rig("apply-slowpass", fake, true, |dir| {
        write_desired(dir, vec![slow.clone(), lazy.clone()])
    })
    .await;
    let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
    // Each pass now probes for 300 ms; send while one is under way.
    r.probe.delay_ms.store(300, Ordering::SeqCst);
    eventually("a reconcile pass is probing", || {
        r.probe.inflight.load(Ordering::SeqCst) > 0
    })
    .await;
    let path = "/node/v1/deployments/lazy/start";
    assert_eq!(
        send(&conn, "POST", path, serde_json::json!(null)).await,
        StatusCode::OK
    );
    assert!(
        r.fake
            .calls()
            .contains(&"start archaic-deploy-lazy".to_string())
    );
    eventually("another pass is probing", || {
        r.probe.inflight.load(Ordering::SeqCst) > 0
    })
    .await;
    let d = dep("fresh", 8302, false);
    let a = apply(
        Phase::Start,
        vec![item("fresh", Action::Create, None)],
        vec![d],
    );
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    done(r);
}

#[tokio::test]
async fn a_stalled_pull_reports_not_started_and_crash_restart_goes_on() {
    let d = dep("kraken", 8300, false);
    let fake = FakeHost::default();
    fake.add(running(&d, "c-kraken", "fleet-a"));
    fake.stall_pull(true);
    let (r, c, me) = rig("apply-stall", fake, true, |dir| {
        write_desired(dir, vec![d.clone()])
    })
    .await;
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let other = dep("other", 8301, false);
    let a = apply(
        Phase::Start,
        vec![item("other", Action::Create, None)],
        vec![other],
    );
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    eventually("the pull is under way", || {
        r.fake.calls().iter().any(|c| c.starts_with("pull"))
    })
    .await;
    // The pull hangs; a crash is restarted all the same.
    r.fake
        .set_state("c-kraken", ContainerState::Exited { code: 1 });
    // Well inside the pull timeout, so the phase still hangs on the pull.
    let restarted = tokio::time::timeout(Duration::from_secs(4), async {
        while !r
            .fake
            .calls()
            .contains(&"start archaic-deploy-kraken".to_string())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        restarted.is_ok(),
        "no restart while the pull hung: {:?}",
        r.fake.calls()
    );
    let steps = steps_until(&mut evs, |s| s.name.as_ref() as &str == "other").await;
    let last = steps.last().unwrap();
    assert!(
        matches!(&last.outcome, StepOutcome::Failed(Fail::NotStarted(w)) if w.contains("no answer")),
        "{last:?}"
    );
    assert!(
        !r.fake
            .calls()
            .contains(&"start archaic-deploy-other".to_string())
    );
    done(r);
}

#[tokio::test]
async fn an_update_replaces_the_container_once_and_adopts_the_new_one() {
    let mut old = dep("kraken", 8300, false);
    let archaic_deploy_core::Settings::Service(s) = &mut old.settings else {
        unreachable!()
    };
    s.args.push("--old".into());
    let new = dep("kraken", 8300, false);
    let fake = FakeHost::default();
    fake.add(running(&old, "c-kraken", "fleet-a"));
    let (r, c, me) = rig("apply-update", fake, true, |dir| {
        write_desired(dir, vec![old.clone()])
    })
    .await;
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let a = apply(
        Phase::Start,
        vec![item("kraken", Action::Update, Some("c-kraken"))],
        vec![new.clone()],
    );
    assert_eq!(put_desired(&conn, &a).await, StatusCode::ACCEPTED);
    let steps = steps_until(&mut evs, |s| s.outcome == StepOutcome::Ready).await;
    let outcomes: Vec<_> = steps.iter().map(|s| s.outcome.clone()).collect();
    assert_eq!(
        outcomes,
        [
            StepOutcome::Stopped,
            StepOutcome::Started,
            StepOutcome::Ready
        ]
    );
    let hb = beat_where(&mut evs, |hb| {
        hb.desired_plan.as_deref() == Some("p1")
            && state_of(hb, "kraken").is_some_and(|(s, _)| s == State::Ready)
    })
    .await;
    assert_eq!(hb.statuses.len(), 1);
    // Later passes keep the new container: no second start, no stop of it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        r.fake.calls(),
        [
            format!("pull {}", new.image),
            "stop c-kraken".into(),
            "start archaic-deploy-kraken".into()
        ]
    );
    let kept: Desired =
        serde_json::from_slice(&std::fs::read(r.dir.join(DESIRED_FILE)).unwrap()).unwrap();
    assert_eq!(kept.deployments, [new]);
    done(r);
}

/// A control that has not heard yet that a container is gone sends the order to stop it once more. Meanwhile one of the same name
/// may run here again: the order is for the container and not for the name.
#[tokio::test]
async fn a_stop_for_a_container_that_is_gone_touches_no_other_of_its_name() {
    let fake = FakeHost::default();
    fake.add(running(&dep("pero", 8300, false), "c-again", "fleet-a"));
    let (r, c, me) = rig("apply-gone", fake, true, |_| {}).await;
    let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
    let stop = apply(
        Phase::Stop,
        vec![item("pero", Action::Delete, Some("c-gone"))],
        vec![],
    );
    let refused = StatusCode::UNPROCESSABLE_ENTITY;
    assert_eq!(put_desired(&conn, &stop).await, refused);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    done(r);
}

/// `d` as another version of it, on a port of its own, and the item that replaces the container `id` with it.
fn change(d: &Deployment, id: &str, port: u16) -> (Deployment, PlanItem) {
    let mut new = d.clone();
    let archaic_deploy_core::Settings::Service(s) = &mut new.settings else {
        unreachable!()
    };
    s.env.insert("CHANGED".into(), "1".into());
    new.placement.port = archaic_deploy_core::Port::try_new(port).unwrap();
    let mut it = item(d.name.as_ref(), Action::Update, Some(id));
    it.from = Some(d.placement.clone());
    it.to = Some(new.placement.clone());
    (new, it)
}

fn kept(r: &Rig) -> Vec<Deployment> {
    let b = std::fs::read(r.dir.join(DESIRED_FILE)).unwrap();
    serde_json::from_slice::<Desired>(&b).unwrap().deployments
}

/// The new one does not get ready: the old one does the work, is told as before, and is looked after. The next plan goes on from there.
#[tokio::test]
async fn an_old_one_works_on_when_the_new_one_does_not_get_ready() {
    let old = dep("pero", 8300, false);
    let (new, it) = change(&old, "c-old", 8301);
    let fake = FakeHost::default();
    fake.add(running(&old, "c-old", "fleet-a"));
    let (r, c, me) = rig("apply-unready", fake, true, |dir| {
        write_desired(dir, vec![old.clone()])
    })
    .await;
    r.probe.dead.lock().unwrap().push(8301);
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    let start = apply(Phase::Start, vec![it], vec![new.clone()]);
    assert_eq!(put_desired(&conn, &start).await, StatusCode::ACCEPTED);
    let said = tokio::time::timeout(WAIT, async {
        while let Some(ev) = evs.next().await {
            if let NodeEvent::Apply(a) = ev
                && let StepOutcome::Progress { why: Some(w), .. } = a.step.outcome
                && w.contains("did not take over")
            {
                return w;
            }
        }
        String::new()
    });
    let said = said.await.unwrap();
    let new_name = container_spec(&new, None).unwrap().name;
    assert!(said.contains(&format!("docker rm -f {new_name}")), "{said}");
    let hb = beat_where(&mut evs, |hb| hb.desired_plan.as_deref() == Some("p1")).await;
    assert_eq!(state_of(&hb, "pero").unwrap().0, State::Ready);
    assert!(
        !r.fake.calls().contains(&"stop c-old".to_owned()),
        "{:?}",
        r.fake.calls()
    );
    assert_eq!(r.fake.containers().len(), 2);
    assert!(kept(&r) == [old.clone()], "calls go to the old one");
    // it dies: the node brings it back beside the new one that still loads
    r.fake
        .set_state("c-old", ContainerState::Exited { code: 1 });
    let again = || {
        r.fake
            .calls()
            .iter()
            .filter(|c| c.starts_with("start"))
            .count()
            == 2
    };
    eventually("the old one is started again", again).await;
    // the new one answers at last, and a plan finds both: it keeps the new one and deletes the old one
    r.probe.dead.lock().unwrap().clear();
    let old_name = container_spec(&old, None).unwrap().name;
    let id = r
        .fake
        .containers()
        .into_iter()
        .find(|c| c.name == old_name)
        .unwrap()
        .id;
    let keep = item("pero", Action::Keep, None);
    let stop = apply(
        Phase::Stop,
        vec![keep, item("pero", Action::Delete, Some(&id.0))],
        vec![new.clone()],
    );
    assert_eq!(put_when_free(&conn, &stop).await, StatusCode::ACCEPTED);
    let steps = steps_until(&mut evs, |s| s.outcome == StepOutcome::Stopped).await;
    assert_eq!(steps.last().unwrap().action, Action::Delete);
    eventually("the new one has taken over", || kept(&r) == [new.clone()]).await;
    let left: Vec<_> = r.fake.containers().into_iter().map(|c| c.name).collect();
    assert_eq!(left, [new_name]);
    done(r);
}

/// The container of a deployment that stays is no other one's to stop.
#[tokio::test]
async fn the_container_of_what_stays_is_not_deleted() {
    let d = dep("pero", 8300, false);
    let fake = FakeHost::default();
    fake.add(running(&d, "c-own", "fleet-a"));
    let (r, c, me) = rig("apply-own", fake, true, |dir| {
        write_desired(dir, vec![d.clone()])
    })
    .await;
    let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
    let stop = apply(
        Phase::Stop,
        vec![item("pero", Action::Delete, Some("c-own"))],
        vec![d],
    );
    assert_eq!(
        put_desired(&conn, &stop).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    done(r);
}

/// Another policy is no other container: nothing is replaced, so nothing stops.
#[tokio::test]
async fn a_new_policy_of_what_is_kept_stops_nothing() {
    let (old, mut new) = (dep("pero", 8300, false), dep("pero", 8300, false));
    new.policy = dep("pero", 8300, true).policy;
    let fake = FakeHost::default();
    fake.add(running(&old, "c-pero", "fleet-a"));
    fake.add(running(&dep("other", 8302, false), "c-other", "fleet-a"));
    let (r, c, me) = rig("apply-policy", fake, true, |dir| {
        write_desired(dir, vec![old.clone()])
    })
    .await;
    let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
    let items = vec![
        item("pero", Action::Keep, Some("c-pero")),
        item("other", Action::Delete, Some("c-other")),
    ];
    let stop = apply(Phase::Stop, items, vec![new.clone()]);
    assert_eq!(put_desired(&conn, &stop).await, StatusCode::ACCEPTED);
    eventually("the new policy holds", || kept(&r) == [new.clone()]).await;
    assert_eq!(r.fake.calls(), ["stop c-other"]);
    done(r);
}

/// The control says that somebody uses it. That holds nothing up: what counts are the calls that the old one still has (drain.rs).
#[tokio::test]
async fn an_old_one_that_somebody_uses_and_that_has_no_calls_goes() {
    let old = dep("pero", 8300, false);
    let (new, it) = change(&old, "c-old", 8301);
    let fake = FakeHost::default();
    fake.add(running(&old, "c-old", "fleet-a"));
    let (r, c, me) = rig("apply-late", fake, true, |dir| {
        write_desired(dir, vec![old.clone()])
    })
    .await;
    let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
    beat_where(&mut evs, |hb| {
        state_of(hb, "pero").is_some_and(|(s, _)| s == State::Ready)
    })
    .await;
    send(
        &conn,
        "PUT",
        "/node/v1/leases",
        serde_json::json!({"pero": 1}),
    )
    .await;
    let start = apply(Phase::Start, vec![it], vec![new.clone()]);
    assert_eq!(put_desired(&conn, &start).await, StatusCode::ACCEPTED);
    eventually("the new one has taken over", || kept(&r) == [new.clone()]).await;
    eventually("the old one is stopped", || {
        r.fake.calls().contains(&"stop c-old".to_owned())
    })
    .await;
    done(r);
}

/// Beside the old one or after it, in the folder of another or its own: what starts has the walls that the plan says.
#[tokio::test]
async fn the_one_that_replaces_a_closed_one_has_the_same_walls() {
    use archaic_deploy_core::{Closed, Interrupts, Port};
    let closed = |port: u16, digest: &str| {
        let mut v = serde_json::to_value(dep("glue-vote-0", port, false)).unwrap();
        v["service"] = "glue-vote".into();
        v["image"] = format!("reg.test/archaic/glue-vote@sha256:{digest}").into();
        v["settings"] = serde_json::json!({"gpu_memory_mib": 0, "closed": "function"});
        serde_json::from_value::<Deployment>(v).unwrap()
    };
    for why in [None, Some(Interrupts::Asked)] {
        let old = closed(8300, DIGEST);
        let mut new = closed(8301, &DIGEST.replace('a', "b"));
        let fake = FakeHost::default();
        fake.add(running(&old, "c-old", "fleet-a"));
        let (r, c, me) = rig("apply-walls", fake, true, |dir| {
            write_desired(dir, vec![old.clone()])
        })
        .await;
        let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
        let mut it = item("glue-vote-0", Action::Update, Some("c-old"));
        (it.from, it.to) = (Some(old.placement.clone()), Some(new.placement.clone()));
        it.interrupts = why;
        // without them it is refused before anything stops
        let archaic_deploy_core::Settings::Service(s) = &mut new.settings else {
            unreachable!()
        };
        s.closed = None;
        let open = apply(Phase::Start, vec![it.clone()], vec![new.clone()]);
        assert_eq!(
            put_desired(&conn, &open).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let archaic_deploy_core::Settings::Service(s) = &mut new.settings else {
            unreachable!()
        };
        s.closed = Some(Closed::Function);
        let start = apply(Phase::Start, vec![it], vec![new.clone()]);
        assert_eq!(put_desired(&conn, &start).await, StatusCode::ACCEPTED);
        eventually("the new one has taken over", || kept(&r) == [new.clone()]).await;
        // the record can be written before the one stops and before the other starts, so both are waited for
        let (start, stop) = ("start archaic-deploy-glue-vote-0", "stop c-old");
        eventually("the one has stopped and the other started", || {
            let calls = r.fake.calls();
            [start, stop].iter().all(|w| calls.iter().any(|c| c == w))
        })
        .await;
        let order: Vec<_> = r
            .fake
            .calls()
            .into_iter()
            .filter(|c| !c.starts_with("pull"))
            .collect();
        let want = if why.is_none() {
            [start, stop]
        } else {
            [stop, start]
        };
        assert_eq!(order, want);
        let spec = r.fake.started().remove(0);
        assert_eq!((spec.closed, spec.cpu_only), (Some(Closed::Function), true));
        // each has a user of its own while both run
        assert_ne!(spec.user(), container_spec(&old, None).unwrap().user());
        assert_eq!(new.placement.port, Port::try_new(8301).unwrap());
        drop(evs.next().await);
        done(r);
    }
}

/// Whoever plans knows by it what this node can do; one of 0.5.0 says nothing.
#[tokio::test]
async fn every_answer_says_the_version() {
    let (r, c, me) = rig("apply-version", FakeHost::default(), true, |_| {}).await;
    let conn = c.as_ref().unwrap().node_conn(&me, &Limits::default()).await;
    for path in ["/node/v1/events", "/node/v1/deployments/nobody/logs"] {
        let q = Request::get(path).body(Body::empty()).unwrap();
        let a = conn.send(q).await.unwrap();
        let v = a.headers().get(archaic_deploy_core::VERSION_HEADER);
        assert_eq!(v.unwrap(), env!("CARGO_PKG_VERSION"), "{path}");
    }
    done(r);
}

/// The node dies at any point of a change that has to stop the old one first. Started again it goes on with the new one, and never
/// runs both.
#[tokio::test]
async fn a_node_started_again_in_the_middle_of_a_change_runs_one() {
    let old = dep("pero", 8300, false);
    let (new, mut it) = change(&old, "c-old", 8301);
    it.interrupts = Some(archaic_deploy_core::Interrupts::Asked);
    // where both would have the same port, the new one is all that runs, wherever it died
    let mut same = new.clone();
    same.placement.port = old.placement.port;
    let mut first = it.clone();
    first.to = Some(same.placement.clone());
    for (at_stop, new, it) in [
        (true, &same, &first),
        (false, &same, &first),
        (false, &new, &it),
    ] {
        let fake = FakeHost::default();
        fake.add(running(&old, "c-old", "fleet-a"));
        let (r, c, me) = rig("apply-died", fake.clone(), true, |dir| {
            write_desired(dir, vec![old.clone()])
        })
        .await;
        let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
        fake.stall(at_stop, !at_stop);
        let start = apply(Phase::Start, vec![it.clone()], vec![new.clone()]);
        assert_eq!(put_desired(&conn, &start).await, StatusCode::ACCEPTED);
        eventually("it is in the middle", || {
            fake.calls().contains(&"stalled".into())
        })
        .await;
        r.node.abort();
        let list = std::fs::read(r.dir.join(DESIRED_FILE)).unwrap();
        fake.stall(false, false);
        let (again, _c, _me) = rig("apply-again", fake.clone(), false, |dir| {
            std::fs::write(dir.join(DESIRED_FILE), &list).unwrap()
        })
        .await;
        let name = container_spec(new, None).unwrap().name;
        let one = || {
            fake.containers()
                .iter()
                .map(|c| c.name.clone())
                .eq([name.clone()])
        };
        eventually("only the new one runs", one).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(one(), "{:?}", fake.containers());
        let starts = fake
            .calls()
            .iter()
            .filter(|c| c.starts_with("start"))
            .count();
        assert_eq!(starts, 1, "{:?}", fake.calls());
        done(again);
        done(r);
    }
}

/// The control goes away in the middle of a phase and is started again: the node ends the phase by itself, and the new connection
/// says so. What the control then sends a second time finds nothing to do and stops nothing.
#[tokio::test]
async fn a_control_started_again_in_the_middle_finds_the_phase_done() {
    let old = dep("pero", 8300, false);
    let (new, it) = change(&old, "c-old", 8301);
    let fake = FakeHost::default();
    fake.add(running(&old, "c-old", "fleet-a"));
    let (r, c, me) = rig("apply-control", fake, true, |dir| {
        write_desired(dir, vec![old.clone()])
    })
    .await;
    let c = c.unwrap();
    // the new one is not ready before the control is gone
    r.probe.dead.lock().unwrap().push(8301);
    let start = apply(Phase::Start, vec![it], vec![new.clone()]);
    {
        let (conn, evs) = connect(&c, &me).await;
        assert_eq!(put_desired(&conn, &start).await, StatusCode::ACCEPTED);
        let begun = || r.fake.calls().iter().any(|c| c.starts_with("start"));
        eventually("the new one is started", begun).await;
        drop(evs);
        drop(conn);
    }
    r.probe.dead.lock().unwrap().clear();
    let (conn, mut evs) = connect(&c, &me).await;
    let hb = beat_where(&mut evs, |hb| hb.desired_plan.as_deref() == Some("p1")).await;
    assert!(kept(&r) == [new.clone()]);
    let there: Vec<_> = hb.containers.iter().map(|c| c.name.clone()).collect();
    assert_eq!(there, [container_spec(&new, None).unwrap().name]);
    let before = r.fake.calls();
    assert_eq!(
        put_when_free(&conn, &start).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(r.fake.calls(), before);
    done(r);
}

/// Only what really stops is written down before: one that is left alone, as calls are going on, keeps its declaration.
#[tokio::test]
async fn the_list_before_the_stop_has_only_what_stops() {
    let (busy, idle) = (dep("busy", 8300, false), dep("idle", 8301, false));
    let (busy_new, mut a) = change(&busy, "c-busy", 8300);
    let (idle_new, b) = change(&idle, "c-idle", 8301);
    a.leases = Some(1);
    let fake = FakeHost::default();
    fake.add(running(&busy, "c-busy", "fleet-a"));
    fake.add(running(&idle, "c-idle", "fleet-a"));
    let list = vec![busy.clone(), idle.clone()];
    let (r, c, me) = rig("apply-list", fake.clone(), true, |dir| {
        write_desired(dir, list)
    })
    .await;
    let (conn, _evs) = connect(c.as_ref().unwrap(), &me).await;
    fake.stall(false, true);
    let start = apply(Phase::Start, vec![a, b], vec![busy_new, idle_new.clone()]);
    assert_eq!(put_desired(&conn, &start).await, StatusCode::ACCEPTED);
    eventually("it is in the middle", || {
        fake.calls().contains(&"stalled".into())
    })
    .await;
    assert!(kept(&r) == [busy, idle_new]);
    done(r);
}

/// A crash on a node that went back to 0.5.0 leaves two of one content: the dead one under the name with digits, and the running one
/// under the name without, or the other way round. The dead one can be deleted, and nothing else that has this content.
#[tokio::test]
async fn only_the_dead_twin_of_a_running_container_is_deleted() {
    let d = dep("pero", 8300, false);
    let exited = ContainerState::Exited { code: 137 };
    let of = |id: &str, name: Option<&str>, state| {
        let mut c = running(&d, id, "fleet-a");
        c.name = name.map_or(c.name.clone(), str::to_owned);
        c.state = state;
        c
    };
    let plain = Some("archaic-deploy-pero");
    let run = ContainerState::Running;
    let other = {
        let mut c = of("c-dead", None, exited);
        c.labels
            .insert(LABEL_SPEC_HASH.into(), "of another content".into());
        c
    };
    let theirs = {
        let mut c = of("c-dead", plain, exited);
        c.labels.insert(LABEL_FLEET.into(), "fleet-b".into());
        c
    };
    // what is there, which is to go, and whether it may
    let cases = [
        (
            "dead with digits, the other runs",
            vec![of("c-dead", None, exited), of("c-good", plain, run)],
            "c-dead",
            true,
        ),
        (
            "dead without digits, the other runs",
            vec![of("c-dead", plain, exited), of("c-good", None, run)],
            "c-dead",
            true,
        ),
        (
            "dead and of another content",
            vec![other, of("c-good", None, run)],
            "c-dead",
            true,
        ),
        (
            "the one that runs",
            vec![of("c-dead", None, exited), of("c-good", plain, run)],
            "c-good",
            false,
        ),
        (
            "both run",
            vec![of("c-dead", None, run), of("c-good", plain, run)],
            "c-dead",
            false,
        ),
        (
            "both are dead",
            vec![of("c-dead", None, exited), of("c-good", plain, exited)],
            "c-dead",
            false,
        ),
        (
            "dead and alone",
            vec![of("c-dead", None, exited)],
            "c-dead",
            false,
        ),
        (
            "under a name that somebody else gave",
            vec![
                of("c-dead", Some("archaic-deploy-pero-old"), exited),
                of("c-good", None, run),
            ],
            "c-dead",
            false,
        ),
        (
            "of another fleet",
            vec![theirs, of("c-good", None, run)],
            "c-dead",
            false,
        ),
    ];
    for (n, (what, there, gone, may)) in cases.into_iter().enumerate() {
        let fake = FakeHost::default();
        there.into_iter().for_each(|c| fake.add(c));
        // nobody brings anything back meanwhile
        let held = dep("nobody", 8390, true);
        let (r, c, me) = rig(&format!("apply-twin{n}"), fake, true, |dir| {
            write_desired(dir, vec![held])
        })
        .await;
        let (conn, mut evs) = connect(c.as_ref().unwrap(), &me).await;
        let items = vec![
            item("pero", Action::Keep, None),
            item("pero", Action::Delete, Some(gone)),
        ];
        let stop = apply(Phase::Stop, items, vec![d.clone()]);
        let st = put_desired(&conn, &stop).await;
        if may {
            assert_eq!(st, StatusCode::ACCEPTED, "{what}");
            steps_until(&mut evs, |s| s.outcome == StepOutcome::Stopped).await;
            let ids: Vec<_> = r.fake.containers().into_iter().map(|c| c.id.0).collect();
            assert_eq!(ids, ["c-good"], "{what}");
        } else {
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{what}");
            assert!(r.fake.calls().is_empty(), "{what}: {:?}", r.fake.calls());
        }
        done(r);
    }
}
