//! Someone else changes the containers beside a running manager: what runs is the truth of what runs, the file is
//! the truth of what to start, and what someone stopped stays stopped.
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use archaic_deploy_core::*;
use support::*;

const URL: &str = "http://127.0.0.1:8300";

struct Rig {
    host: Arc<FakeHost>,
    there: Arc<FakeHost>,
    probe: Arc<FakeProbe>,
    clock: Arc<FakeClock>,
    mgr: Arc<Manager>,
    /// What the file says now; `None`: it can't be read.
    file: Arc<Mutex<Option<DeploymentsFile>>>,
}

/// `(name, model, port, vLLM's sequences, policy)`: the sequences tell two specs of one model apart.
type One<'a> = (&'a str, &'a str, u16, u32, &'a str);

fn file(ds: &[One]) -> DeploymentsFile {
    let mut y = "hosts:\n  here: {kind: local}\n  there: {kind: local}\ndeployments:\n".to_string();
    for (name, model, port, seqs, policy) in ds {
        y += &format!(
            "  - {{name: {name}, service: vllm, image: \"v/v:1\", settings: {{model: {model}, max_model_len: 4096, \
             gpu_memory_utilization: 0.4, max_num_seqs: {seqs}}}, placement: {{host: here, gpu: 0, port: {port}, \
             bind: 127.0.0.1}}, policy: {policy}}}\n"
        );
    }
    DeploymentsFile::from_yaml(&y).unwrap()
}

fn one(model: &str, seqs: u32, policy: &str) -> DeploymentsFile {
    file(&[("qwen", model, 8300, seqs, policy)])
}

fn n(s: &str) -> DeploymentName {
    DeploymentName::try_new(s).unwrap()
}

impl Rig {
    /// A manager over the same machine, as after a restart.
    fn manager(&self) -> Arc<Manager> {
        let here = HostName::try_new("here").unwrap();
        let there = HostName::try_new("there").unwrap();
        let mut m = Manager::new(
            BTreeMap::from([
                (here.clone(), self.host.clone() as Arc<dyn Host>),
                (there.clone(), self.there.clone() as Arc<dyn Host>),
            ]),
            BTreeMap::from([(here, HostSpec::Local), (there, HostSpec::Local)]),
            self.probe.clone(),
            self.clock.clone(),
            Timing::default(),
        );
        let f = self.file.clone();
        m.set_owner("tests");
        let read = move || f.lock().unwrap().clone().ok_or("cut short".to_string());
        m.set_source(Arc::new(read));
        Arc::new(m)
    }

    fn write(&self, f: &DeploymentsFile) {
        *self.file.lock().unwrap() = Some(f.clone());
    }

    fn serves(&self, model: &str) {
        self.probe.set(
            URL,
            Observed {
                health: Some(HealthReport {
                    ok: true,
                    model: None,
                }),
                models: Some(vec![ModelEntry {
                    id: model.into(),
                    max_model_len: Some(4096),
                }]),
            },
        );
    }

    fn st(&self) -> Status {
        self.mgr.status(&n("qwen")).unwrap()
    }

    /// An hour of passes: every delay and timeout is over.
    async fn hour(&self) {
        for _ in 0..240 {
            self.clock.advance(15);
            self.mgr.reconcile().await;
        }
    }

    fn started(&self) -> usize {
        self.host.started().len()
    }
}

/// `f` applied and ready, serving `model`.
async fn rig(f: &DeploymentsFile, model: &str) -> Rig {
    let host = Arc::new(FakeHost::new());
    host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 24000,
        holders: vec![],
    }]);
    let mut r = Rig {
        host,
        there: Arc::new(FakeHost::new()),
        probe: Arc::new(FakeProbe::new()),
        clock: Arc::new(FakeClock::new(1000)),
        mgr: Arc::new(Manager::new(
            BTreeMap::new(),
            BTreeMap::new(),
            Arc::new(FakeProbe::new()),
            Arc::new(FakeClock::new(0)),
            Timing::default(),
        )),
        file: Arc::default(),
    };
    r.mgr = r.manager();
    r.write(f);
    r.serves(model);
    r.mgr.apply(f).await.unwrap();
    // one on demand waits for a call
    let _ = r.mgr.wake(&n("qwen")).await;
    for _ in 0..3 {
        r.mgr.reconcile().await;
    }
    assert_eq!(r.st().state, State::Ready);
    r
}

#[tokio::test]
async fn a_container_replaced_with_the_new_spec_is_taken_over() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    let new = one("org/a", 16, "always_on");
    r.write(&new);
    r.host.run_outside("theirs", &new.deployments[0]);
    r.mgr.reconcile().await;
    assert_eq!((r.st().state, r.st().held), (State::Starting, false));
    r.hour().await;
    assert_eq!(r.st().state, State::Ready);
    assert_eq!(r.host.running("qwen"), ["theirs"]);
    assert_eq!(r.started(), 1, "only the first one was started here");
    assert_eq!(r.mgr.declared()[0].0, new.deployments[0]);
    // it is ours now: a crash starts it again, with the new spec
    r.host
        .set_container_state("theirs", ContainerState::Exited { code: 1 });
    r.mgr.reconcile().await;
    r.clock.advance(10);
    r.mgr.reconcile().await;
    let last = r.host.started().pop().unwrap();
    assert!(last.args.contains(&"16".to_string()), "{:?}", last.args);
}

/// The two steps of someone's hand, a pass between them.
#[tokio::test]
async fn a_pass_between_the_stop_and_the_new_start_starts_nothing() {
    for policy in ["always_on", "on_demand"] {
        let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
        let new = one("org/b", 8, policy);
        r.host.remove_outside("qwen");
        r.hour().await;
        assert_eq!((r.st().state, r.st().held), (State::Stopped, true));
        assert_eq!(r.started(), 1);
        r.write(&new);
        r.serves("org/b");
        r.host.run_outside("theirs", &new.deployments[0]);
        r.hour().await;
        assert_eq!((r.st().state, r.started()), (State::Ready, 1), "{policy}");
        assert_eq!(r.host.running("qwen"), ["theirs"]);
    }
}

/// The file still has the old spec, or can't be read: what they run is served if it answers as declared, and never
/// stopped or replaced.
#[tokio::test]
async fn a_container_of_a_spec_we_do_not_know_is_left_running() {
    for readable in [true, false] {
        let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
        if !readable {
            *r.file.lock().unwrap() = None;
        }
        // the same model with other settings: served
        let theirs = one("org/a", 16, "always_on");
        r.host.run_outside("other", &theirs.deployments[0]);
        r.hour().await;
        assert_eq!(r.st().state, State::Ready);
        // another model: refused, with what to do
        let theirs = one("org/b", 8, "always_on");
        r.host.run_outside("wrong", &theirs.deployments[0]);
        r.serves("org/b");
        r.hour().await;
        let s = r.st();
        assert_eq!(s.state, State::Failed);
        let why = s.last_failure.unwrap();
        assert!(
            why.contains("org/b") && why.contains("left running"),
            "{why}"
        );
        assert_eq!(r.host.running("qwen"), ["wrong"]);
        assert!(!r.host.calls().iter().any(|c| c.starts_with("stop")));
        assert_eq!(r.started(), 1);
        // the file put right, the same container is served
        r.write(&theirs);
        r.hour().await;
        assert_eq!(
            (r.st().state, r.host.running("qwen")),
            (State::Ready, vec!["wrong".to_string()])
        );
    }
}

/// The hand-over: a server that runs before us and does not match the file.
#[tokio::test]
async fn a_running_server_that_does_not_match_is_refused_and_not_stopped() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    r.serves("org/b");
    for labelled in [true, false] {
        if labelled {
            let d = &one("org/b", 8, "always_on").deployments[0];
            r.host.run_outside("prod", d);
        } else {
            // an old agent reports no labels
            r.host.remove_outside("qwen");
            r.host
                .add_container("prod", "qwen", ContainerState::Running);
        }
        let m = r.manager();
        m.apply(&one("org/a", 8, "always_on")).await.unwrap();
        for _ in 0..240 {
            r.clock.advance(15);
            m.reconcile().await;
        }
        let s = m.status(&n("qwen")).unwrap();
        assert_eq!(s.state, State::Failed);
        assert!(s.last_failure.unwrap().contains("left running"));
        assert_eq!(r.host.running("qwen"), ["prod"], "labelled: {labelled}");
    }
    // one that asks for it gets it replaced
    let m = r.manager();
    m.apply(&one("org/a", 8, "always_on")).await.unwrap();
    m.reconcile().await;
    m.start(&n("qwen")).await.unwrap();
    assert_eq!(r.host.running("qwen"), ["c-qwen"]);
}

#[tokio::test]
async fn what_someone_stopped_stays_stopped_also_after_a_restart() {
    for (policy, outside) in [
        ("always_on", false),
        ("always_on", true),
        ("on_demand", false),
        ("on_demand", true),
    ] {
        let f = one("org/a", 8, "always_on");
        let r = rig(&f, "org/a").await;
        let f = one("org/a", 8, policy);
        r.write(&f);
        r.mgr.apply(&f).await.unwrap();
        r.mgr.start(&n("qwen")).await.ok();
        r.hour().await;
        let before = r.started();
        if outside {
            r.host.remove_outside("qwen");
        } else {
            r.mgr.stop(&n("qwen")).await.unwrap();
        }
        r.hour().await;
        assert!(r.st().held, "{policy} {outside}");
        let need = Need {
            service: ServiceKind::Vllm,
            model: None,
            min_context: None,
        };
        assert!(matches!(r.mgr.resolve(&need), Resolution::Unavailable(_)));
        // the next process is told what was held
        let m = r.manager();
        m.set_held(Ok(BTreeSet::from([n("qwen")])));
        m.apply(&f).await.unwrap();
        for _ in 0..240 {
            r.clock.advance(15);
            m.reconcile().await;
        }
        let s = m.status(&n("qwen")).unwrap();
        assert_eq!((s.state, s.held), (State::Stopped, true));
        assert!(matches!(m.resolve(&need), Resolution::Unavailable(_)));
        assert_eq!(r.started(), before, "{policy} {outside}");
        // a start ends it, and so does a container someone runs
        m.start(&n("qwen")).await.unwrap();
        assert!(!m.status(&n("qwen")).unwrap().held);
        let m = r.manager();
        m.set_held(Ok(BTreeSet::from([n("qwen")])));
        m.apply(&f).await.unwrap();
        let s = m.status(&n("qwen")).unwrap();
        assert_eq!((s.state, s.held), (State::Starting, false));
    }
}

/// A stop of ours beside a pass that sees the container gone.
#[tokio::test]
async fn a_stop_that_finds_it_stopped_already_is_a_stop() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    r.host.remove_outside("qwen");
    assert_eq!(r.mgr.stop(&n("qwen")).await.unwrap().state, State::Stopped);
    assert!(r.st().held);
}

#[tokio::test]
async fn a_restart_reads_the_file_again() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    let crash = async || {
        r.host
            .set_container_state("c-qwen", ContainerState::Exited { code: 1 });
        r.mgr.reconcile().await;
        r.clock.advance(10);
        r.mgr.reconcile().await;
    };
    r.write(&one("org/a", 16, "always_on"));
    crash().await;
    let args = r.host.started().pop().unwrap().args;
    assert!(args.contains(&"16".to_string()), "{args:?}");
    // a file that can't be read, or a declaration beside another on its port: the one we have
    for bad in [None, Some(9)] {
        *r.file.lock().unwrap() = bad.map(|_: i32| {
            let mut f = one("org/a", 32, "always_on");
            f.deployments[0].placement.host = HostName::try_new("nowhere").unwrap();
            f
        });
        r.hour().await;
        let k = r.started();
        crash().await;
        let args = r.host.started().pop().unwrap().args;
        assert!(args.contains(&"16".to_string()), "{args:?}");
        assert_eq!(r.started(), k + 1);
    }
    // gone from the file: not started again
    r.hour().await;
    r.write(&file(&[]));
    let k = r.started();
    crash().await;
    r.hour().await;
    assert_eq!((r.st().held, r.started()), (false, k));
    assert!(r.st().last_failure.unwrap().contains("no longer in the"));
}

/// A deployment made through the API is not the file's, and replaces what runs.
#[tokio::test]
async fn a_deployment_of_the_api_keeps_its_declaration() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    let api = one("org/a", 24, "always_on").deployments.remove(0);
    let theirs = one("org/a", 16, "always_on");
    r.host.run_outside("theirs", &theirs.deployments[0]);
    r.mgr.deploy(api).await.unwrap();
    assert_eq!(r.host.running("qwen").len(), 1);
    r.hour().await;
    r.host
        .set_container_state("c-qwen", ContainerState::Exited { code: 1 });
    r.mgr.reconcile().await;
    r.clock.advance(10);
    r.mgr.reconcile().await;
    let args = r.host.started().pop().unwrap().args;
    assert!(args.contains(&"24".to_string()), "{args:?}");
}

/// A node's containers are its control's: one that is missing is started again.
#[tokio::test]
async fn a_node_starts_what_is_missing() {
    let f = one("org/a", 8, "always_on");
    let r = rig(&f, "org/a").await;
    let m = r.manager();
    m.set_adopt_by_hash(true);
    m.apply(&f).await.unwrap();
    r.host.remove_outside("qwen");
    for _ in 0..3 {
        r.clock.advance(15);
        m.reconcile().await;
    }
    assert_eq!(r.host.running("qwen").len(), 1);
}

const IDLE: &str = "{kind: on_demand, idle_stop_minutes: 1}";

fn vllm() -> Need {
    Need {
        service: ServiceKind::Vllm,
        model: None,
        min_context: None,
    }
}

impl Rig {
    fn silent(&self) {
        self.probe.set(URL, Observed::default());
    }

    async fn crash(&self) {
        let id = self.host.running("qwen").remove(0);
        self.host
            .set_container_state(&id, ContainerState::Exited { code: 1 });
        self.mgr.reconcile().await;
    }

    fn last_args(&self) -> Vec<String> {
        self.host.started().pop().unwrap().args
    }
}

/// A benchmark on a card: nobody calls it, and it is not ours to stop, whatever its spec.
#[tokio::test]
async fn the_idle_timer_leaves_what_someone_else_started() {
    for seqs in [8, 16] {
        let r = rig(&one("org/a", 8, IDLE), "org/a").await;
        r.host
            .run_outside("bench", &one("org/a", seqs, IDLE).deployments[0]);
        r.hour().await;
        assert_eq!(r.host.running("qwen"), ["bench"], "{seqs}");
        assert!(!r.st().ours);
        assert!(r.mgr.stop(&n("qwen")).await.unwrap().ours, "none is left");
        assert_eq!(r.started(), 1);
    }
}

/// Not ours, and silent for long: left running whatever its labels, the reason given, taken back when it answers.
#[tokio::test]
async fn a_silent_container_of_someone_else_is_left_and_taken_back() {
    for labelled in [true, false] {
        for was_ready in [true, false] {
            let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
            if labelled {
                r.host
                    .run_outside("theirs", &one("org/a", 16, "always_on").deployments[0]);
            } else {
                r.host.remove_outside("qwen");
                r.host
                    .add_container("theirs", "qwen", ContainerState::Running);
            }
            if was_ready {
                for _ in 0..4 {
                    r.mgr.reconcile().await;
                }
                assert_eq!(r.st().state, State::Ready);
            }
            r.silent();
            r.hour().await;
            assert_eq!(r.host.running("qwen"), ["theirs"], "{labelled} {was_ready}");
            let why = r.st().last_failure.unwrap();
            assert!(why.contains("left running"), "{why}");
            assert_eq!((r.st().state, r.started()), (State::Failed, 1));
            r.serves("org/a");
            r.hour().await;
            assert_eq!((r.st().state, r.started()), (State::Ready, 1));
            assert_eq!(r.st().last_failure, None);
        }
    }
}

/// Our own container after an edit of the file and a restart of ours: its spec is an old one, and it is still ours.
#[tokio::test]
async fn our_own_container_stays_ours_over_an_edit_and_a_restart() {
    let mut r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    let new = one("org/a", 16, "always_on");
    r.write(&new);
    r.mgr = r.manager();
    r.mgr.apply(&new).await.unwrap();
    for _ in 0..4 {
        r.mgr.reconcile().await;
    }
    assert_eq!((r.st().state, r.started()), (State::Ready, 1));
    assert!(r.st().ours);
    r.silent();
    for _ in 0..45 {
        r.clock.advance(15);
        r.mgr.reconcile().await;
    }
    assert_eq!(r.started(), 2, "hung for ten minutes: started again");
    assert!(r.last_args().contains(&"16".to_string()));
}

#[tokio::test]
async fn an_explicit_start_never_runs_an_old_spec() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    r.mgr.stop(&n("qwen")).await.unwrap();
    let mut bad = one("org/a", 32, "always_on");
    bad.deployments[0].placement.host = HostName::try_new("nowhere").unwrap();
    for (file, why) in [
        (None, "can't be read"),
        (Some(bad), "nowhere"),
        (Some(file(&[])), "no longer in the"),
    ] {
        *r.file.lock().unwrap() = file;
        let e = r.mgr.start(&n("qwen")).await.unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
        assert_eq!((r.st().state, r.st().held), (State::Stopped, true));
    }
    assert_eq!(r.started(), 1);
}

/// Two deployments trade their shares: valid together, not against the ones in memory.
#[tokio::test]
async fn two_deployments_can_trade_their_shares_and_ports() {
    let pair = |a: f64, b: f64, pa: u16, pb: u16| {
        let y = [("q", a, pa), ("z", b, pb)].map(|(name, u, port)| {
            format!(
                "  - {{name: {name}, service: vllm, image: \"v/v:1\", settings: {{model: org/{name}, max_model_len: 4096, \
                 gpu_memory_utilization: {u}}}, placement: {{host: here, gpu: 0, port: {port}, bind: 127.0.0.1}}, \
                 policy: on_demand}}\n"
            )
        });
        DeploymentsFile::from_yaml(&format!(
            "hosts:\n  here: {{kind: local}}\n  there: {{kind: local}}\ndeployments:\n{}",
            y.concat()
        ))
        .unwrap()
    };
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    let m = r.manager();
    r.host.remove_outside("qwen");
    m.apply(&pair(0.3, 0.6, 8301, 8302)).await.unwrap();
    r.write(&pair(0.6, 0.3, 8302, 8301));
    m.start(&n("q")).await.unwrap();
    assert!(
        r.last_args().contains(&"0.6".to_string()),
        "{:?}",
        r.last_args()
    );
    m.start(&n("z")).await.unwrap();
    assert!(
        r.last_args().contains(&"0.3".to_string()),
        "{:?}",
        r.last_args()
    );
}

#[tokio::test]
async fn a_restart_from_an_old_declaration_says_why() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    *r.file.lock().unwrap() = None;
    r.crash().await;
    r.clock.advance(10);
    r.mgr.reconcile().await;
    assert_eq!(r.started(), 2);
    let why = r.st().last_failure.unwrap();
    assert!(why.contains("can't be read"), "{why}");
}

#[tokio::test]
async fn one_stopped_by_its_idle_timer_can_be_stopped_for_good() {
    let r = rig(&one("org/a", 8, IDLE), "org/a").await;
    r.hour().await;
    assert_eq!((r.st().state, r.st().held), (State::Stopped, false));
    assert!(r.mgr.stop(&n("qwen")).await.unwrap().held);
    assert!(matches!(r.mgr.resolve(&vllm()), Resolution::Unavailable(_)));
}

/// `docker stop`, a pass, `docker rm`: a stop by hand, not a crash.
#[tokio::test]
async fn a_container_removed_after_its_exit_was_stopped() {
    for policy in ["always_on", "on_demand"] {
        let r = rig(&one("org/a", 8, policy), "org/a").await;
        r.crash().await;
        assert_eq!(r.st().state, State::Failed);
        r.host.remove_outside("qwen");
        if policy == "on_demand" {
            // a call before the next pass
            let wait = std::time::Duration::ZERO;
            r.mgr.ensure(&vllm(), wait).await.unwrap_err();
        }
        r.hour().await;
        assert_eq!((r.st().state, r.st().held), (State::Stopped, true));
        assert_eq!(r.started(), 1, "{policy}");
    }
}

#[tokio::test]
async fn one_that_moved_to_another_host_is_adopted_there() {
    let moved = |f: &DeploymentsFile| {
        let mut f = f.clone();
        f.deployments[0].placement.host = HostName::try_new("there").unwrap();
        f
    };
    let old = one("org/a", 8, "always_on");
    for by in ["pass", "start", "restart"] {
        let mut r = rig(&old, "org/a").await;
        let new = moved(&old);
        r.host.remove_outside("qwen");
        r.mgr.reconcile().await;
        assert!(r.st().held);
        r.write(&new);
        r.there.run_outside("theirs", &new.deployments[0]);
        match by {
            "start" => drop(r.mgr.start(&n("qwen")).await.unwrap()),
            "restart" => {
                r.mgr = r.manager();
                r.mgr.set_held(Ok(BTreeSet::from([n("qwen")])));
                r.mgr.apply(&new).await.unwrap();
            }
            _ => {}
        }
        r.hour().await;
        assert_eq!((r.st().state, r.st().held), (State::Ready, false), "{by}");
        assert_eq!(r.st().host.to_string(), "there");
        assert_eq!((r.started(), r.there.started().len()), (1, 0));
        r.mgr.stop(&n("qwen")).await.unwrap();
        assert!(r.there.running("qwen").is_empty(), "stopped where it runs");
    }
}

/// A valid file with half of its entries, as an editor may leave it for a moment.
#[tokio::test]
async fn half_a_file_holds_nothing_for_good() {
    let f = one("org/a", 8, "always_on");
    let r = rig(&f, "org/a").await;
    r.write(&file(&[]));
    r.crash().await;
    r.clock.advance(10);
    r.mgr.reconcile().await;
    assert_eq!((r.started(), r.st().held), (1, false));
    r.write(&f);
    r.clock.advance(15);
    r.mgr.reconcile().await;
    r.hour().await;
    assert_eq!((r.st().state, r.started()), (State::Ready, 2));
}

/// The record of what someone stopped is broken: nothing is started by surprise, and the reason is in the status.
#[tokio::test]
async fn when_it_is_not_known_what_was_stopped_nothing_is_started() {
    let f = one("org/a", 8, "always_on");
    let mut r = rig(&f, "org/a").await;
    // what runs goes on
    r.mgr = r.manager();
    r.mgr.set_held(Err("cut short".into()));
    r.mgr.apply(&f).await.unwrap();
    r.hour().await;
    assert_eq!((r.st().state, r.started()), (State::Ready, 1));
    r.host.remove_outside("qwen");
    r.mgr = r.manager();
    r.mgr.set_held(Err("cut short".into()));
    r.mgr.apply(&f).await.unwrap();
    r.hour().await;
    assert_eq!((r.st().held, r.started()), (true, 1));
    assert!(r.st().last_failure.unwrap().contains("cut short"));
    assert_eq!(r.mgr.held(), BTreeSet::from([n("qwen")]));
    r.mgr.start(&n("qwen")).await.unwrap();
    assert!(r.mgr.held().is_empty());
}

#[tokio::test]
async fn a_held_name_without_a_valid_declaration_stays_held() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    let m = r.manager();
    m.set_held(Ok(BTreeSet::from([n("other")])));
    m.apply(&one("org/a", 8, "always_on")).await.unwrap();
    assert_eq!(m.held(), BTreeSet::from([n("other")]));
}

/// Its containers can't be listed: one may run there, so none is started over it.
#[tokio::test]
async fn a_host_that_does_not_answer_gets_no_second_container() {
    let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
    r.crash().await;
    r.host.set_down(true);
    r.hour().await;
    assert_eq!(r.started(), 1);
    r.host.set_down(false);
    r.host
        .run_outside("theirs", &one("org/a", 16, "always_on").deployments[0]);
    r.mgr.start(&n("qwen")).await.unwrap();
    assert_eq!(r.host.running("qwen"), ["theirs"]);
}

/// Nobody is told to wait for one that will not be started.
#[tokio::test]
async fn one_the_file_no_longer_has_is_not_startable() {
    let f = one("org/a", 8, IDLE);
    let r = rig(&f, "org/a").await;
    r.hour().await;
    assert!(matches!(r.mgr.resolve(&vllm()), Resolution::Startable(_)));
    r.write(&file(&[]));
    r.mgr.reconcile().await;
    assert!(matches!(r.mgr.resolve(&vllm()), Resolution::Unavailable(_)));
    r.write(&f);
    r.mgr.reconcile().await;
    assert!(matches!(r.mgr.resolve(&vllm()), Resolution::Startable(_)));
}

/// Someone runs a stopped one, and it is stopped again before a pass saw it.
#[tokio::test]
async fn a_stop_looks_for_what_runs_first() {
    let f = one("org/a", 8, "always_on");
    let r = rig(&f, "org/a").await;
    r.mgr.stop(&n("qwen")).await.unwrap();
    r.host.run_outside("theirs", &f.deployments[0]);
    r.mgr.stop(&n("qwen")).await.unwrap();
    assert!(r.host.running("qwen").is_empty());
    r.hour().await;
    assert_eq!((r.st().state, r.st().held), (State::Stopped, true));
    // what runs there is not known: no stop is promised
    r.host.set_down(true);
    r.mgr.stop(&n("qwen")).await.unwrap_err();
    assert!(r.st().held, "as it was");
}

/// The host takes longer than the restart delay to remove the container.
#[tokio::test]
async fn a_slow_stop_is_not_taken_for_a_crash() {
    for fails in [false, true] {
        let r = rig(&one("org/a", 8, "always_on"), "org/a").await;
        let gate = Arc::new(tokio::sync::Notify::new());
        r.host.set_stop_gate(gate.clone());
        r.host.set_stop_fails(fails);
        let m = r.mgr.clone();
        let stop = tokio::spawn(async move { m.stop(&n("qwen")).await });
        while !r.host.calls().iter().any(|c| c.starts_with("stop")) {
            tokio::task::yield_now().await;
        }
        for _ in 0..3 {
            r.clock.advance(15);
            // a restart would wait at the gate as well
            tokio::select! {
                () = r.mgr.reconcile() => {}
                () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
        assert_eq!(r.started(), 1);
        gate.notify_one();
        assert_eq!(stop.await.unwrap().is_err(), fails);
        assert_eq!(r.st().held, !fails);
        assert_eq!(
            r.host
                .calls()
                .iter()
                .filter(|c| c.starts_with("stop"))
                .count(),
            1
        );
    }
}
