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
    probe: Arc<FakeProbe>,
    clock: Arc<FakeClock>,
    mgr: Arc<Manager>,
    /// What the file says now; `None`: it can't be read.
    file: Arc<Mutex<Option<DeploymentsFile>>>,
}

/// `(name, model, port, vLLM's sequences, policy)`: the sequences tell two specs of one model apart.
type One<'a> = (&'a str, &'a str, u16, u32, &'a str);

fn file(ds: &[One]) -> DeploymentsFile {
    let mut y = "hosts:\n  here: {kind: local}\ndeployments:\n".to_string();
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
        let m = Manager::new(
            BTreeMap::from([(here.clone(), self.host.clone() as Arc<dyn Host>)]),
            BTreeMap::from([(here, HostSpec::Local)]),
            self.probe.clone(),
            self.clock.clone(),
            Timing::default(),
        );
        let f = self.file.clone();
        m.set_source(Arc::new(move || f.lock().unwrap().clone()));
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
        m.set_held(BTreeSet::from([n("qwen")]));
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
        m.set_held(BTreeSet::from([n("qwen")]));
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
    assert_eq!((r.st().state, r.started()), (State::Stopped, k));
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
