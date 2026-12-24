//! Calls change over before a container stops: real services behind the node, containers made up.

mod support;

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{
    Action, Clock, ContainerId, ContainerState, Deployment, DeploymentName, HostName,
    LABEL_SPEC_HASH, ManagedContainer, PlanItem, Settings, Timing, container_spec, hash_of,
};
use archaic_deploy_fleet::wire::{Draining, NodeApply, NodeEvent, Phase};
use archaic_deploy_fleet::{Identity, Limits, NodeConn, sse_events};
use archaic_deploy_node::{DESIRED_FILE, Desired, NodeState, PolicyHost, RunCfg, run};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use futures_util::{Stream, StreamExt};
use http_body_util::BodyExt;
use support::fake::{FakeClock, FakeHost, SwitchProbe};
use support::{control, paired_state, temp_dir};
use tokio::sync::Semaphore;

const DIGEST: &str = "a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";
const WAIT: Duration = Duration::from_secs(20);

/// Version `v` of the one service, on `port`.
fn version(v: &str, port: u16) -> Deployment {
    let mut d: Deployment = serde_json::from_value(serde_json::json!({
        "name": "pero",
        "service": "kraken",
        "image": format!("reg.test/archaic/deploy-kraken@sha256:{DIGEST}"),
        "settings": {"gpu_memory_mib": 0},
        "placement": {"host": "node1", "gpu": 0, "port": port, "bind": "127.0.0.1", "cpu_only": true},
        "policy": "always_on",
    }))
    .unwrap();
    let Settings::Service(s) = &mut d.settings else {
        unreachable!()
    };
    s.env.insert("VERSION".into(), v.into());
    d
}

/// Says who it is, and on `/slow` only once it is let go. A call that reaches it while no container of its port runs is lost, as with
/// a real one that was stopped.
async fn service(
    v: &'static str,
    fake: FakeHost,
    go: Arc<Semaphore>,
    slow: Arc<AtomicUsize>,
) -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let runs = move || {
        let all = fake.containers();
        all.iter()
            .any(|c| c.port == Some(port) && c.state == ContainerState::Running)
    };
    let (here, there) = (runs.clone(), runs);
    let app = Router::new()
        .route(
            "/who",
            get(async move || match here() {
                true => (StatusCode::OK, v),
                false => (StatusCode::BAD_GATEWAY, "stopped"),
            }),
        )
        .route(
            "/slow",
            get(async move || {
                slow.fetch_add(1, Ordering::SeqCst);
                let _go = go.acquire().await.unwrap();
                match there() {
                    true => (StatusCode::OK, v),
                    false => (StatusCode::BAD_GATEWAY, "stopped"),
                }
            }),
        );
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    port
}

type Events = Pin<Box<dyn Stream<Item = NodeEvent> + Send>>;

struct Rig {
    fake: FakeHost,
    probe: SwitchProbe,
    clock: FakeClock,
    dir: PathBuf,
    node: tokio::task::JoinHandle<()>,
    control: support::Control,
    me: Identity,
    conn: Arc<NodeConn>,
    evs: Events,
    v1: Deployment,
    v2: Deployment,
    /// One permit lets every slow call end.
    go: Arc<Semaphore>,
    /// Slow calls that have arrived.
    slow: Arc<AtomicUsize>,
}

fn start(
    dir: &std::path::Path,
    fake: &FakeHost,
    probe: &SwitchProbe,
    clock: &FakeClock,
) -> tokio::task::JoinHandle<()> {
    let policy = AgentPolicy::for_node("reg.test", vec![], vec![]).unwrap();
    let host = Arc::new(PolicyHost::new(fake.clone(), policy, "fleet-a".into()).unwrap());
    let mut cfg = RunCfg::new(NodeState::load(dir).unwrap());
    cfg.heartbeat = Duration::from_millis(50);
    cfg.backoff_min = Duration::from_millis(50);
    cfg.backoff_max = Duration::from_millis(100);
    cfg.tick = Duration::from_millis(20);
    cfg.poll = Duration::from_millis(10);
    cfg.timing = Timing {
        start_timeout_secs: 5,
        restart_delay_secs: 0,
        ..Timing::default()
    };
    tokio::spawn(run(
        cfg,
        host,
        Arc::new(probe.clone()),
        Arc::new(clock.clone()),
    ))
}

async fn connect(c: &support::Control, me: &Identity) -> (Arc<NodeConn>, Events) {
    let conn = c.node_conn(me, &Limits::default()).await;
    let req = Request::get("/node/v1/events").body(Body::empty()).unwrap();
    let res = conn.send(req).await.unwrap();
    let evs = sse_events(res.into_body(), 1 << 20).filter_map(|e| std::future::ready(e.ok()));
    (Arc::new(conn), Box::pin(evs))
}

/// A node that runs version 1, and has a service for each of the two.
async fn rig(name: &str) -> Rig {
    let (fake, go, slow) = (
        FakeHost::default(),
        Arc::new(Semaphore::new(0)),
        Arc::default(),
    );
    let v1 = version(
        "1",
        service("1", fake.clone(), go.clone(), Arc::clone(&slow)).await,
    );
    let v2 = version(
        "2",
        service("2", fake.clone(), go.clone(), Arc::clone(&slow)).await,
    );
    let control = control().await;
    let dir = temp_dir(name);
    let me = paired_state(&dir, &control);
    let desired = Desired {
        plan_id: Some("p0".into()),
        deployments: vec![v1.clone()],
    };
    std::fs::write(
        dir.join(DESIRED_FILE),
        serde_json::to_vec(&desired).unwrap(),
    )
    .unwrap();
    fake.add(container(&v1, "c-1"));
    let (probe, clock) = (SwitchProbe::up(), FakeClock::new(1_000));
    let node = start(&dir, &fake, &probe, &clock);
    let (conn, evs) = connect(&control, &me).await;
    let r = Rig {
        fake,
        probe,
        clock,
        dir,
        node,
        control,
        me,
        conn,
        evs,
        v1,
        v2,
        go,
        slow,
    };
    until("version 1 answers", async || who(&r.conn).await.1 == "1").await;
    r
}

fn container(d: &Deployment, id: &str) -> ManagedContainer {
    let spec = container_spec(d, Some("fleet-a")).unwrap();
    ManagedContainer {
        id: ContainerId(id.into()),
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

async fn until(what: &str, mut ok: impl AsyncFnMut() -> bool) {
    let all = async {
        while !ok().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let r = tokio::time::timeout(WAIT, all).await;
    r.unwrap_or_else(|_| panic!("never: {what}"));
}

async fn ask(conn: &NodeConn, path: &str) -> (StatusCode, String) {
    let req = Request::get(format!("/svc/pero/{path}"))
        .body(Body::empty())
        .unwrap();
    let res = conn.send(req).await.unwrap();
    let st = res.status();
    let b = res.into_body().collect().await.map(|b| b.to_bytes());
    (
        st,
        b.map_or("broken".into(), |b| {
            String::from_utf8_lossy(&b).into_owned()
        }),
    )
}

async fn who(conn: &NodeConn) -> (StatusCode, String) {
    ask(conn, "who").await
}

impl Rig {
    /// A call that waits in the service.
    async fn slow_call(&self) -> tokio::task::JoinHandle<(StatusCode, String)> {
        let before = self.slow.load(Ordering::SeqCst);
        let conn = self.conn.clone();
        let call = tokio::spawn(async move { ask(&conn, "slow").await });
        until("the slow call is there", async || {
            self.slow.load(Ordering::SeqCst) > before
        })
        .await;
        call
    }

    fn id_of(&self, d: &Deployment) -> Option<ContainerId> {
        let hash = hash_of(d).unwrap();
        let all = self.fake.containers();
        all.into_iter()
            .find(|c| c.labels.get(LABEL_SPEC_HASH) == Some(&hash))
            .map(|c| c.id)
    }

    async fn send(&self, phase: Phase, items: Vec<PlanItem>, d: &Deployment) {
        let a = NodeApply {
            plan_id: "p1".into(),
            plan_hash: "h".into(),
            actor: "admin".into(),
            phase,
            items,
            deployments: vec![d.clone()],
            allow_moves: false,
            force_leases: false,
            proceed_without: Default::default(),
        };
        let b = serde_json::to_vec(&a).unwrap();
        until("the node takes the phase", async || {
            let req = Request::put("/node/v1/desired").header("content-type", "application/json");
            let res = self
                .conn
                .send(req.body(Body::from(b.clone())).unwrap())
                .await
                .unwrap();
            assert!(
                [202, 409].contains(&res.status().as_u16()),
                "{}",
                res.status()
            );
            res.status() == 202
        })
        .await;
    }

    /// From the one that has the calls to the other.
    async fn change(&self, from: &Deployment, to: &Deployment) {
        let it = PlanItem {
            from: Some(from.placement.clone()),
            ..item(Action::Update, self.id_of(from), Some(to))
        };
        self.send(Phase::Start, vec![it], to).await;
        until("it is written down", async || self.kept() == [to.clone()]).await;
    }

    fn kept(&self) -> Vec<Deployment> {
        let b = std::fs::read(self.dir.join(DESIRED_FILE)).unwrap();
        serde_json::from_slice::<Desired>(&b).unwrap().deployments
    }

    /// Of a heartbeat that satisfies `ok`.
    async fn draining(&mut self, ok: impl Fn(&[Draining]) -> bool) -> Vec<Draining> {
        let all = async {
            loop {
                if let Some(NodeEvent::Heartbeat(hb)) = self.evs.next().await
                    && ok(&hb.draining)
                {
                    return hb.draining;
                }
            }
        };
        tokio::time::timeout(WAIT, all)
            .await
            .expect("no such heartbeat")
    }

    async fn stopped(&self, id: &str) {
        let what = format!("stop {id}");
        until(&what, async || self.fake.calls().contains(&what)).await;
    }

    fn end(self) {
        self.node.abort();
        let _ = std::fs::remove_dir_all(self.dir);
    }
}

fn item(action: Action, container: Option<ContainerId>, to: Option<&Deployment>) -> PlanItem {
    PlanItem {
        name: DeploymentName::try_new("pero").unwrap(),
        action,
        host: HostName::try_new("node1").unwrap(),
        from: None,
        to: to.map(|d| d.placement.clone()),
        container,
        leases: Some(3),
        reason: String::new(),
        interrupts: None,
    }
}

/// The whole of it: new calls go to the new one, the call that goes on ends at the old one, and only then that one is stopped. The
/// heartbeat says how many calls it still has. Nobody has to force anything, though the control says that three use it.
#[tokio::test]
async fn new_calls_go_to_the_new_one_and_the_old_one_ends_its_own() {
    let mut r = rig("drain-whole").await;
    let slow = r.slow_call().await;
    let (v1, v2) = (r.v1.clone(), r.v2.clone());
    r.change(&v1, &v2).await;
    assert_eq!(who(&r.conn).await, (StatusCode::OK, "2".into()));
    let old = r.draining(|d| !d.is_empty()).await;
    assert_eq!((old[0].container.0.as_str(), old[0].calls), ("c-1", 1));
    assert_eq!(old[0].until, 1_600, "ten minutes from the change");
    assert!(!r.fake.calls().contains(&"stop c-1".to_owned()));
    assert!(!slow.is_finished());
    r.go.add_permits(1);
    assert_eq!(slow.await.unwrap(), (StatusCode::OK, "1".into()));
    r.stopped("c-1").await;
    r.draining(|d| d.is_empty()).await;
    assert_eq!(who(&r.conn).await.1, "2");
    r.end();
}

/// A control of before 0.7.0 refuses a heartbeat with a field that it does not know, and would take the node for silent.
#[tokio::test]
async fn an_older_control_is_not_told_what_it_does_not_know() {
    for (version, told) in [("0.6.2", false), ("0.7.0", true), ("1.0.0", true)] {
        let r = rig("drain-older").await;
        let slow = r.slow_call().await;
        let (v1, v2) = (r.v1.clone(), r.v2.clone());
        r.change(&v1, &v2).await;
        let req = Request::get("/node/v1/events").header("archaic-deploy-version", version);
        let res = r.conn.send(req.body(Body::empty()).unwrap()).await.unwrap();
        let evs = sse_events(res.into_body(), 1 << 20);
        let beats = evs.filter_map(|e| {
            std::future::ready(match e.unwrap() {
                NodeEvent::Heartbeat(hb) => Some(hb),
                _ => None,
            })
        });
        let beat = std::pin::pin!(beats).next().await.unwrap();
        assert!(!slow.is_finished() && beat.containers.len() == 2);
        assert_eq!(!beat.draining.is_empty(), told, "{version}");
        r.go.add_permits(1);
        slow.await.unwrap();
        r.end();
    }
}

/// Without calls it goes at once, inside the phase, as before.
#[tokio::test]
async fn an_old_one_without_calls_goes_at_once() {
    let r = rig("drain-idle").await;
    let (v1, v2) = (r.v1.clone(), r.v2.clone());
    r.change(&v1, &v2).await;
    assert!(
        r.fake.calls().contains(&"stop c-1".to_owned()),
        "{:?}",
        r.fake.calls()
    );
    r.end();
}

#[tokio::test]
async fn a_call_that_never_ends_holds_it_only_so_long() {
    let r = rig("drain-long").await;
    let slow = r.slow_call().await;
    let (v1, v2) = (r.v1.clone(), r.v2.clone());
    r.change(&v1, &v2).await;
    r.clock.advance(599);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!r.fake.calls().contains(&"stop c-1".to_owned()));
    r.clock.advance(1);
    r.stopped("c-1").await;
    slow.abort();
    r.end();
}

/// The new one stops answering right after the change: as long as the old one is there, it does the work, and it is not stopped.
#[tokio::test]
async fn while_the_new_one_cannot_the_old_one_does_the_work() {
    let r = rig("drain-back").await;
    let slow = r.slow_call().await;
    let (v1, v2) = (r.v1.clone(), r.v2.clone());
    r.change(&v1, &v2).await;
    r.probe
        .dead
        .lock()
        .unwrap()
        .push(v2.placement.port.into_inner());
    until("the old one answers", async || who(&r.conn).await.1 == "1").await;
    r.go.add_permits(1);
    assert_eq!(slow.await.unwrap().0, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(who(&r.conn).await, (StatusCode::OK, "1".into()));
    r.probe.dead.lock().unwrap().clear();
    r.stopped("c-1").await;
    assert_eq!(who(&r.conn).await, (StatusCode::OK, "2".into()));
    r.end();
}

/// Somebody stops the service by hand: then no old one answers in its place.
#[tokio::test]
async fn one_that_was_stopped_by_hand_does_not_answer_from_its_old_container() {
    let r = rig("drain-held").await;
    let _slow = r.slow_call().await;
    let (v1, v2) = (r.v1.clone(), r.v2.clone());
    r.change(&v1, &v2).await;
    until("it is stopped", async || {
        let req = Request::post("/node/v1/deployments/pero/stop")
            .body(Body::empty())
            .unwrap();
        r.conn.send(req).await.unwrap().status().is_success()
    })
    .await;
    assert_eq!(who(&r.conn).await.0, StatusCode::SERVICE_UNAVAILABLE);
    r.end();
}

/// The node is started again while the old one ends its calls. They are lost with the node, as they went through it: so the old one is
/// stopped, and the new one goes on.
#[tokio::test]
async fn a_node_that_is_started_again_stops_the_old_one() {
    let mut r = rig("drain-restart").await;
    let slow = r.slow_call().await;
    let (v1, v2) = (r.v1.clone(), r.v2.clone());
    r.change(&v1, &v2).await;
    r.node.abort();
    slow.abort();
    r.node = start(&r.dir, &r.fake, &r.probe, &r.clock);
    r.stopped("c-1").await;
    (r.conn, r.evs) = connect(&r.control, &r.me).await;
    until("version 2 answers", async || who(&r.conn).await.1 == "2").await;
    assert_eq!(r.fake.containers().len(), 1);
    r.end();
}

/// It dies between the change and writing down what it runs. Then the old one is what it knows of: it goes on, and is not stopped for
/// a change that nobody remembers.
#[tokio::test]
async fn a_node_that_forgot_the_change_keeps_the_old_one() {
    let mut r = rig("drain-forgot").await;
    let slow = r.slow_call().await;
    let (v1, v2) = (r.v1.clone(), r.v2.clone());
    r.change(&v1, &v2).await;
    r.node.abort();
    slow.abort();
    let d = Desired {
        plan_id: Some("p0".into()),
        deployments: vec![v1],
    };
    std::fs::write(r.dir.join(DESIRED_FILE), serde_json::to_vec(&d).unwrap()).unwrap();
    r.node = start(&r.dir, &r.fake, &r.probe, &r.clock);
    (r.conn, r.evs) = connect(&r.control, &r.me).await;
    until("version 1 answers", async || who(&r.conn).await.1 == "1").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!r.fake.calls().contains(&"stop c-1".to_owned()));
    r.end();
}

/// Docker is just making or removing some container, and holds it for long. No call to another one waits for that.
#[tokio::test]
async fn a_container_that_docker_holds_holds_up_no_call() {
    let r = rig("drain-held-by-docker").await;
    r.fake.stall_list(true);
    let answer = tokio::time::timeout(Duration::from_secs(5), who(&r.conn)).await;
    r.fake.stall_list(false);
    assert_eq!(answer.expect("in time"), (StatusCode::OK, "1".into()));
    r.end();
}

/// Two containers of a deployment run, as an earlier apply leaves them, and the plan keeps the one that has no calls. They change over
/// before the other one is deleted.
#[tokio::test]
async fn a_deletion_beside_the_one_that_stays_hands_its_calls_over() {
    let mut r = rig("drain-delete").await;
    let slow = r.slow_call().await;
    let v2 = r.v2.clone();
    r.fake.add(container(&v2, "c-2"));
    let items = vec![
        item(Action::Keep, Some(ContainerId("c-2".into())), Some(&v2)),
        item(Action::Delete, Some(ContainerId("c-1".into())), None),
    ];
    r.send(Phase::Stop, items, &v2).await;
    r.draining(|d| !d.is_empty()).await;
    until("it is written down", async || r.kept() == [v2.clone()]).await;
    assert_eq!(who(&r.conn).await, (StatusCode::OK, "2".into()));
    r.go.add_permits(1);
    assert_eq!(slow.await.unwrap(), (StatusCode::OK, "1".into()));
    r.stopped("c-1").await;
    r.end();
}

/// There and back, again and again, while callers go on calling and some calls take long: each one is answered, and an old one
/// that is wanted again is not started a second time.
#[tokio::test(flavor = "multi_thread")]
async fn there_and_back_under_load_loses_no_call() {
    let r = rig("drain-load").await;
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callers: Vec<_> = (0..6)
        .map(|_| {
            let (conn, over) = (r.conn.clone(), over.clone());
            tokio::spawn(async move {
                let (mut n, mut bad) = (0, vec![]);
                while !over.load(Ordering::SeqCst) {
                    let a = who(&conn).await;
                    n += 1;
                    if a.0 != StatusCode::OK {
                        bad.push(a);
                    }
                    // each call is a connection of its own, and the machine has only so many: without a pause they run out
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                (n, bad)
            })
        })
        .collect();
    let (mut a, mut b) = (r.v1.clone(), r.v2.clone());
    for round in 0..12 {
        // every other time the old one still has a call when it is wanted again
        let slow = match round % 2 {
            0 => Some(r.slow_call().await),
            _ => None,
        };
        r.change(&a, &b).await;
        if let Some(slow) = slow {
            r.change(&b, &a).await;
            r.change(&a, &b).await;
            r.go.add_permits(1);
            let s = slow.await.unwrap();
            assert_eq!(s.0, StatusCode::OK, "round {round}: {s:?}");
            r.go.forget_permits(1);
        }
        std::mem::swap(&mut a, &mut b);
    }
    over.store(true, Ordering::SeqCst);
    let mut all = 0;
    for c in callers {
        let (n, bad) = c.await.unwrap();
        assert!(
            bad.is_empty(),
            "{} of {n}: {:?}",
            bad.len(),
            &bad[..bad.len().min(3)]
        );
        all += n;
    }
    assert!(all > 50, "{all}");
    r.end();
}

impl Rig {
    /// The other way round as a control plans it while both run: the old one is kept, and the new one goes.
    async fn back(&self) {
        let new = self.id_of(&self.v2);
        let items = vec![
            item(Action::Keep, self.id_of(&self.v1), Some(&self.v1)),
            item(Action::Delete, new, None),
        ];
        self.send(Phase::Stop, items, &self.v1).await;
        until("version 1 is back", async || {
            who(&self.conn).await == (StatusCode::OK, "1".into())
        })
        .await;
        until("that is written down", async || {
            self.kept() == [self.v1.clone()]
        })
        .await;
    }

    fn refused(&self) -> usize {
        let calls = self.fake.calls();
        calls.iter().filter(|c| c.starts_with("refused")).count()
    }
}

/// Docker does not get the old one stopped, so it runs on. Its content is wanted again, and it takes the calls as before.
#[tokio::test]
async fn an_old_one_that_docker_does_not_stop_can_come_back() {
    let r = rig("drain-stop-refused").await;
    r.fake.refuse_stop(true);
    r.change(&r.v1, &r.v2).await;
    assert_eq!(who(&r.conn).await.1, "2");
    r.fake.refuse_stop(false);
    r.back().await;
    assert!(
        r.fake.containers().iter().any(|c| c.id.0 == "c-1"),
        "it was never stopped"
    );
    r.end();
}

/// The same after a last call, with the stop refused again and again: there is a pause between two tries, and no plan waits for it.
#[tokio::test]
async fn a_stop_that_is_refused_again_and_again_holds_up_no_plan() {
    let r = rig("drain-stop-refused-again").await;
    let call = r.slow_call().await;
    r.change(&r.v1, &r.v2).await;
    r.fake.refuse_stop(true);
    r.go.add_permits(1);
    assert_eq!(call.await.unwrap(), (StatusCode::OK, "1".into()));
    until("a stop is refused", async || r.refused() > 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        r.refused(),
        1,
        "the clock stands, so it is not time for another try"
    );
    r.clock.advance(6);
    until("it is tried again", async || r.refused() > 1).await;
    // the new one can still not be stopped, but the old one has the calls again
    r.back().await;
    r.end();
}

/// The stop neither succeeds nor fails, and the content is wanted back. The plan ends and says what a person can do.
#[tokio::test]
async fn a_stop_without_an_end_ends_the_plan_that_waits_for_it() {
    let mut r = rig("drain-stop-hangs").await;
    let call = r.slow_call().await;
    r.change(&r.v1, &r.v2).await;
    r.fake.stall(true, false);
    r.go.add_permits(1);
    call.await.unwrap();
    until("the stop hangs", async || {
        r.fake.calls().contains(&"stalled".into())
    })
    .await;
    let items = vec![item(Action::Delete, r.id_of(&r.v2), None)];
    r.send(Phase::Stop, items, &r.v1).await;
    let said = async {
        loop {
            if let Some(NodeEvent::Apply(a)) = r.evs.next().await {
                let said = format!("{:?}", a.step.outcome);
                if said.contains("is being stopped") {
                    return said;
                }
            }
        }
    };
    let said = tokio::time::timeout(WAIT, said).await.expect("it ends");
    assert!(
        said.contains("NotStarted") && said.contains("docker rm -f"),
        "{said}"
    );
    assert_eq!(who(&r.conn).await, (StatusCode::OK, "2".into()));
    // a plan that deletes the one that is just being stopped does not stop it a second time
    let items = vec![
        item(Action::Keep, r.id_of(&r.v2), Some(&r.v2)),
        item(Action::Delete, r.id_of(&r.v1), None),
    ];
    r.send(Phase::Stop, items, &r.v2).await;
    r.send(
        Phase::Stop,
        vec![item(Action::Keep, r.id_of(&r.v2), Some(&r.v2))],
        &r.v2,
    )
    .await;
    let calls = r.fake.calls();
    assert_eq!(
        calls.iter().filter(|c| *c == "stalled").count(),
        1,
        "{calls:?}"
    );
    r.end();
}

/// Somebody applies again while the old one ends its calls: its time does not begin anew.
#[tokio::test]
async fn another_apply_gives_an_old_one_no_more_time() {
    let mut r = rig("drain-again").await;
    let call = r.slow_call().await;
    r.change(&r.v1, &r.v2).await;
    let first = r.draining(|d| d.len() == 1).await[0].until;
    r.clock.advance(100);
    let items = vec![
        item(Action::Keep, r.id_of(&r.v2), Some(&r.v2)),
        item(Action::Delete, r.id_of(&r.v1), None),
    ];
    r.send(Phase::Stop, items, &r.v2.clone()).await;
    // the phase is over when the node takes another one
    r.send(
        Phase::Stop,
        vec![item(Action::Keep, r.id_of(&r.v2), Some(&r.v2))],
        &r.v2,
    )
    .await;
    let now = r.clock.now();
    let _ = r.draining(|_| true).await;
    let again = r.draining(|_| true).await;
    assert_eq!(now, 1_100);
    assert_eq!(again.iter().map(|d| d.until).collect::<Vec<_>>(), [first]);
    r.go.add_permits(1);
    assert_eq!(call.await.unwrap(), (StatusCode::OK, "1".into()));
    r.end();
}

/// Containers with our labels that are not the one that was found ready: bound to another address, or of nobody knows what content on
/// the port of one that has died. They get no calls, wherever they stand in Docker's list.
#[tokio::test]
async fn calls_go_only_to_the_container_that_was_found_ready() {
    let r = rig("drain-strays").await;
    let mut wide = container(&r.v1, "c-wide");
    wide.port_ip = Some(std::net::Ipv4Addr::UNSPECIFIED.into());
    r.fake.add_first(wide);
    assert_eq!(who(&r.conn).await, (StatusCode::OK, "1".into()));
    let mut unknown = container(&r.v1, "c-unknown");
    unknown.labels.remove(LABEL_SPEC_HASH);
    r.fake.add_first(unknown);
    // nor does a new one come
    r.fake.stall(false, true);
    r.fake.set_state("c-1", ContainerState::Exited { code: 1 });
    assert_eq!(who(&r.conn).await.0, StatusCode::SERVICE_UNAVAILABLE);
    r.end();
}
