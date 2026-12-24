use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use archaic_deploy_cli::{fleet::derive_all, run_with_probe};
use archaic_deploy_core::*;
use async_trait::async_trait;
use serde_json::json;
use url::Url;

const ENGINE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/fake-recipes.sh");
const REG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/reg-test.yaml");
const HOSTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/fleet-hosts.yaml"
);

const SCRATCH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/scratch.yaml");

type Log = Arc<Mutex<Vec<String>>>;

/// A host that keeps what it started, with the published port, and logs every call.
#[derive(Default)]
struct Fake {
    st: Arc<Mutex<St>>,
    tag: String,
    shared: Log,
    fail_start: bool,
    fail_stop: Option<String>,
    start_takes: std::time::Duration,
    said: Vec<String>,
    /// MiB of the card that something else takes.
    taken: u64,
    /// Who has the card: a container's id, empty for none, and MiB.
    holders: Vec<(String, u64)>,
    refuses: bool,
    /// Another apply made it first, so Docker refuses the name; it runs a moment later.
    beaten: bool,
}

type St = (Vec<ManagedContainer>, Vec<String>);

fn made(s: St) -> Arc<Mutex<St>> {
    Arc::new(Mutex::new(s))
}

impl Fake {
    fn with(c: Vec<ManagedContainer>) -> Arc<Fake> {
        Arc::new(Fake {
            st: made((c, vec![])),
            ..Fake::default()
        })
    }
    fn tagged(c: Vec<ManagedContainer>, tag: &str, shared: &Log) -> Arc<Fake> {
        Arc::new(Fake {
            st: made((c, vec![])),
            tag: tag.into(),
            shared: shared.clone(),
            ..Fake::default()
        })
    }
    fn failing(c: Vec<ManagedContainer>, start: bool, stop: Option<&str>) -> Arc<Fake> {
        Arc::new(Fake {
            st: made((c, vec![])),
            fail_start: start,
            fail_stop: stop.map(String::from),
            ..Fake::default()
        })
    }
    fn calls(&self) -> Vec<String> {
        self.st.lock().unwrap().1.clone()
    }
    fn containers(&self) -> Vec<ManagedContainer> {
        self.st.lock().unwrap().0.clone()
    }
}

#[async_trait]
impl ContainerRuntime for Fake {
    async fn start(&self, spec: &ContainerSpec) -> Result<ContainerId, HostError> {
        if self.fail_start {
            return Err(HostError::Other("no space left".into()));
        }
        if self.beaten {
            let id = format!("c-{}", spec.labels[LABEL_DEPLOYMENT]);
            let st = self.st.clone();
            for c in st.lock().unwrap().0.iter_mut().filter(|c| c.id.0 == id) {
                c.id.0 = "theirs".into();
                c.state = ContainerState::Exited { code: -1 };
            }
            return Err(HostError::Other("the name is already in use".into()));
        }
        tokio::time::sleep(self.start_takes).await;
        let mut g = self.st.lock().unwrap();
        let dep = spec.labels[LABEL_DEPLOYMENT].clone();
        // without the digits of its content: most tests are not about them
        g.1.push(format!("start archaic-deploy-{dep}"));
        self.shared
            .lock()
            .unwrap()
            .push(format!("{} start archaic-deploy-{dep}", self.tag));
        g.0.retain(|c| c.name != spec.name);
        let mut id = ContainerId(format!("c-{dep}"));
        if g.0.iter().any(|c| c.id == id) {
            id.0 += "-new";
        }
        // as Docker: made, and not started while another container has the port
        let port = spec.publish.map(|p| p.1);
        let held =
            g.0.iter()
                .any(|c| c.port == port && c.state == ContainerState::Running);
        let state = match held {
            true => ContainerState::Exited { code: 128 },
            false => ContainerState::Running,
        };
        g.0.push(ManagedContainer {
            name: spec.name.clone(),
            id: id.clone(),
            deployment: DeploymentName::try_new(dep).unwrap(),
            state,
            labels: spec.labels.clone(),
            image: spec.image.clone(),
            port,
            port_ip: spec.publish.map(|p| p.0),
            address: None,
        });
        Ok(id)
    }
    async fn stop(&self, id: &ContainerId) -> Result<(), HostError> {
        // A real stop is I/O; yielding lets a concurrent printer run first.
        tokio::task::yield_now().await;
        if self.fail_stop.as_deref() == Some(id.0.as_str()) {
            return Err(HostError::Other("stop refused".into()));
        }
        let mut g = self.st.lock().unwrap();
        g.1.push(format!("stop {}", id.0));
        self.shared
            .lock()
            .unwrap()
            .push(format!("{} stop {}", self.tag, id.0));
        g.0.retain(|c| c.id != *id);
        Ok(())
    }
    async fn state(&self, id: &ContainerId) -> Result<ContainerState, HostError> {
        let g = self.st.lock().unwrap();
        Ok(g.0
            .iter()
            .find(|c| c.id == *id)
            .map_or(ContainerState::Missing, |c| c.state))
    }
    async fn logs(&self, _: &ContainerId, _: usize) -> Result<Vec<String>, HostError> {
        Ok(self.said.clone())
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        let now = self.containers();
        // the other apply's container has been seen once before it runs
        let mut g = self.st.lock().unwrap();
        for c in g.0.iter_mut().filter(|c| c.id.0 == "theirs") {
            c.state = ContainerState::Running;
        }
        Ok(now)
    }
    async fn pull(&self, _: &str) -> Result<(), HostError> {
        Ok(())
    }
    async fn takes(&self, _: &ContainerSpec) -> Result<(), HostError> {
        match self.refuses {
            true => Err(HostError::Refused("update the agent".into())),
            false => Ok(()),
        }
    }
}

#[async_trait]
impl GpuSource for Fake {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        Ok(vec![GpuInfo {
            index: 0,
            total_mib: 49152,
            free_mib: 49152 - self.taken,
            holders: self
                .holders
                .iter()
                .map(|(c, mib)| GpuHolder {
                    pid: None,
                    name: "p".into(),
                    used_mib: *mib,
                    container: Some(c.clone()),
                })
                .collect(),
        }])
    }
}

struct Probing(bool);

#[async_trait]
impl Probe for Probing {
    async fn probe(&self, _: &Url, _: ServiceKind) -> Observed {
        if !self.0 {
            return Observed::default();
        }
        Observed {
            health: Some(HealthReport {
                ok: true,
                model: None,
            }),
            models: Some(vec![ModelEntry {
                id: "Qwen/Qwen3-VL-8B-Instruct".into(),
                max_model_len: Some(u32::MAX),
            }]),
        }
    }
}

fn recipe_set(recipe: &str, extra: &[&str]) -> Vec<String> {
    let mut a: Vec<String> = [
        "archaic-deploy",
        "--poll-ms",
        "50",
        "X",
        "--engine",
        ENGINE,
        "--hosts",
        HOSTS,
        "--catalogue",
        REG,
        "--recipes",
        recipe,
    ]
    .map(String::from)
    .into();
    a.extend(extra.iter().map(|s| s.to_string()));
    a
}

async fn run(
    cmd: &str,
    recipe: &str,
    extra: &[&str],
    f: &Arc<Fake>,
    ready: bool,
) -> (i32, String, String) {
    run_on(cmd, recipe, extra, &[("gpu1", f)], ready).await
}

async fn run_on(
    cmd: &str,
    recipe: &str,
    extra: &[&str],
    fakes: &[(&str, &Arc<Fake>)],
    ready: bool,
) -> (i32, String, String) {
    let mut args = recipe_set(recipe, extra);
    args[3] = cmd.into();
    let hosts: BTreeMap<HostName, Arc<dyn Host>> = fakes
        .iter()
        .map(|(n, f)| {
            (
                HostName::try_new(*n).unwrap(),
                Arc::clone(f) as Arc<dyn Host>,
            )
        })
        .collect();
    let (mut o, mut e) = (vec![], vec![]);
    let code = run_with_probe(
        args,
        Some(hosts),
        Some(Arc::new(Probing(ready))),
        &mut o,
        &mut e,
    )
    .await;
    (
        code,
        String::from_utf8(o).unwrap(),
        String::from_utf8(e).unwrap(),
    )
}

async fn apply(extra: &[&str], f: &Arc<Fake>) -> (i32, String, String) {
    run(
        "apply",
        "transcribe-pages",
        &[extra, &["--wait-secs", "5"]].concat(),
        f,
        true,
    )
    .await
}

fn derived() -> Vec<Deployment> {
    derive_all(
        &["transcribe-pages".into()],
        HOSTS.as_ref(),
        &[REG.into()],
        ENGINE,
        &[],
    )
    .unwrap()
    .placed
    .deployments
}

fn mc(dep: &Deployment, fleet: Option<&str>, hash: bool) -> ManagedContainer {
    let mut labels = container_spec(dep, Some("example")).unwrap().labels;
    if !hash {
        labels.remove(LABEL_SPEC_HASH);
    }
    match fleet {
        Some(f) => labels.insert(LABEL_FLEET.into(), f.into()),
        None => labels.remove(LABEL_FLEET),
    };
    ManagedContainer {
        name: container_spec(dep, None).unwrap().name,
        id: ContainerId(format!("c-{}", dep.name)),
        deployment: dep.name.clone(),
        state: ContainerState::Running,
        labels,
        image: container_spec(dep, None).unwrap().image,
        port: Some(dep.placement.port.into_inner()),
        port_ip: None,
        address: None,
    }
}

fn applied() -> Vec<ManagedContainer> {
    derived()
        .iter()
        .map(|d| mc(d, Some("example"), true))
        .collect()
}

fn stray(name: &str, fleet: &str) -> ManagedContainer {
    ManagedContainer {
        name: format!("hand-{name}"),
        id: ContainerId(format!("c-{name}")),
        deployment: DeploymentName::try_new(name).unwrap(),
        state: ContainerState::Running,
        labels: BTreeMap::from([(LABEL_FLEET.into(), fleet.into())]),
        image: "x".into(),
        port: Some(9999),
        port_ip: None,
        address: None,
    }
}

fn pos(calls: &[String], what: &str) -> usize {
    calls
        .iter()
        .position(|c| c == what)
        .unwrap_or_else(|| panic!("{what} not in {calls:?}"))
}

#[tokio::test]
async fn create_starts_and_waits() {
    let f = Fake::with(vec![]);
    let (code, out, err) = apply(&[], &f).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    let n = derived().len();
    assert_eq!(
        f.calls().iter().filter(|c| c.starts_with("start ")).count(),
        n
    );
    assert!(out.contains("pero-0: ready"), "{out}");
}

#[tokio::test]
async fn delete_happens_after_creates_are_ready() {
    let old = derived().remove(0);
    let mut gone = old.clone();
    gone.name = DeploymentName::try_new("old-0").unwrap();
    gone.placement.port = Port::try_new(8399).unwrap();
    let mut live = applied();
    live.retain(|c| c.deployment != old.name);
    live.push(mc(&gone, Some("example"), true));
    let f = Fake::with(live);
    let (code, out, _) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 0, "{out}");
    let c = f.calls();
    assert!(
        pos(&c, &format!("start archaic-deploy-{}", old.name)) < pos(&c, "stop c-old-0"),
        "{c:?}"
    );
    // Not ready: the delete never happens.
    let live2 = vec![mc(&gone, Some("example"), true)];
    let f = Fake::with(live2);
    let (code, out, _) = run(
        "apply",
        "transcribe-pages",
        &["--wait-secs", "1", "--force-leases"],
        &f,
        false,
    )
    .await;
    assert_eq!(code, 1, "{out}");
    assert!(
        !f.calls().iter().any(|c| c.starts_with("stop")),
        "{:?}",
        f.calls()
    );
}

/// The first of several starts is older than the wait before the wait begins.
#[tokio::test]
async fn what_still_loads_when_the_wait_ends_is_left_running_and_named() {
    let f = Arc::new(Fake {
        start_takes: std::time::Duration::from_millis(600),
        ..Fake::default()
    });
    let (code, out, err) = run(
        "apply",
        "transcribe-pages",
        &["--wait-secs", "1", "--force-leases"],
        &f,
        false,
    )
    .await;
    assert_eq!(code, 1, "{out}");
    let c = f.calls();
    assert!(!c.iter().any(|c| c.starts_with("stop")), "{c:?}");
    assert!(err.contains("gave up after 1s waiting for"), "{err}");
}

/// The successor of `old-0` is started and does not get ready; then the same apply again, and again once it is.
#[tokio::test]
async fn a_second_apply_stops_nothing_before_the_successor_is_ready() {
    let mut gone = derived().remove(0);
    gone.name = DeploymentName::try_new("old-0").unwrap();
    gone.placement.port = Port::try_new(8399).unwrap();
    let f = Fake::with(vec![mc(&gone, Some("example"), true)]);
    let again = |ready: bool| {
        let f = f.clone();
        async move {
            let extra = ["--wait-secs", "1", "--force-leases"];
            run("apply", "transcribe-pages", &extra, &f, ready).await
        }
    };
    let (code, out, err) = again(false).await;
    assert_eq!(code, 1, "{out}{err}");
    let started = f.calls().len();
    for _ in 0..2 {
        let (code, out, err) = again(false).await;
        assert_eq!(code, 1, "{out}{err}");
        assert!(err.contains("nothing more was stopped"), "{err}");
        assert!(err.contains("pero-0"), "it says for what it waited: {err}");
        assert_eq!(f.calls().len(), started, "{:?}", f.calls());
    }
    // what never gets ready holds its memory: how to end that
    assert!(out.contains("docker rm -f archaic-deploy-pero-0"), "{out}");
    let (code, out, err) = again(true).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(f.calls()[started..], ["stop c-old-0"]);
    assert!(!out.contains("docker rm"), "{out}");
}

fn exited(mut c: ManagedContainer) -> ManagedContainer {
    c.state = ContainerState::Exited { code: 128 };
    c
}

/// The usual replacement under a new name: both run side by side until the new one is ready, so it needs a port of its own.
#[tokio::test]
async fn a_replacement_under_a_new_name_goes_through_in_one_apply() {
    let mut gone = unpinned();
    let name = gone.name.to_string();
    gone.name = DeploymentName::try_new("old-0").unwrap();
    let mut live = applied();
    live.retain(|c| c.deployment.as_ref() != name);
    live.push(mc(&gone, Some("example"), true));
    let f = Fake::with(live);
    let (code, out, err) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(
        f.calls(),
        [
            format!("start archaic-deploy-{name}"),
            "stop c-old-0".into()
        ]
    );
    let at = |f: &Fake| {
        f.containers()
            .iter()
            .find(|c| c.deployment.as_ref() == name)
            .unwrap()
            .port
    };
    let port = at(&f);
    assert_ne!(port, gone.placement.port.into_inner().into(), "{port:?}");
    // and there it stays, also when the old port is free again
    let (code, out, _) = apply(&["--force-leases"], &f).await;
    assert_eq!((code, f.calls().len(), at(&f)), (0, 2, port), "{out}");
}

/// What an apply of before left behind: made, and never started, because the old one has its port.
#[tokio::test]
async fn a_kept_one_with_a_dead_container_is_started_again() {
    let mut live = applied();
    let last = live.pop().unwrap();
    let name = last.deployment.to_string();
    live.push(exited(last));
    let f = Arc::new(Fake {
        st: made((live, vec![])),
        said: vec!["API_TOKEN=abc123".into()],
        ..Fake::default()
    });
    // no lease count is known and none is needed: the plan has nothing to change
    let (code, out, err) = apply(&[], &f).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(f.calls(), [format!("start archaic-deploy-{name}")]);
    assert!(out.contains("exited with code 128"), "{out}");
    // a log can hold secrets and this output goes to other logs: only the way to it is told
    let way = format!("`docker logs archaic-deploy-{name}-");
    assert!(out.contains(&way) && !out.contains("abc123"), "{out}");
    let (code, out, _) = apply(&[], &f).await;
    assert_eq!((code, f.calls().len()), (0, 1), "{out}");
}

/// An apply that only creates needs no lease count, though something else is dead.
#[tokio::test]
async fn a_dead_one_asks_for_no_lease_counts() {
    let mut live = applied();
    let new = live.remove(0).deployment;
    let last = live.pop().unwrap();
    let dead = last.deployment.to_string();
    live.push(exited(last));
    let f = Fake::with(live);
    let (code, out, err) = apply(&[], &f).await;
    assert_eq!(code, 0, "{out}{err}");
    let mut calls = f.calls();
    calls.sort();
    let mut both = [new.to_string(), dead].map(|n| format!("start archaic-deploy-{n}"));
    both.sort();
    assert_eq!(calls, both);
}

/// One that cannot start holds up a deletion until it is named, and only then.
#[tokio::test]
async fn an_apply_gets_past_a_dead_one_that_cannot_start_when_it_is_named() {
    let mut live = applied();
    let last = live.pop().unwrap();
    let name = last.deployment.to_string();
    live.push(exited(last));
    let mut gone = derived().remove(0);
    gone.name = DeploymentName::try_new("old-0").unwrap();
    gone.placement.port = Port::try_new(8399).unwrap();
    live.push(mc(&gone, Some("example"), true));
    let f = Fake::failing(live, true, None);
    let (code, out, err) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 1, "{out}{err}");
    assert!(err.contains(&name) && f.calls().is_empty(), "{err}");
    let past = ["--force-leases", "--proceed-without", &name];
    let (code, out, err) = apply(&past, &f).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(f.calls(), ["stop c-old-0"]);
}

/// Its port is pinned and an old one has it: it can't start, and the answer at that port is not its own.
#[tokio::test]
async fn an_answer_at_the_port_of_a_container_that_does_not_run_is_not_its_own() {
    let mut gone = pinned();
    let name = gone.name.to_string();
    gone.name = DeploymentName::try_new("old-0").unwrap();
    let mut live = applied();
    live.retain(|c| c.deployment.as_ref() != name);
    live.push(mc(&gone, Some("example"), true));
    let f = Fake::with(live);
    // nobody restarts it on a host without a node, so there is nothing to wait for
    let begun = std::time::Instant::now();
    let extra = ["--wait-secs", "60", "--force-leases"];
    for _ in 0..2 {
        let (code, out, err) = run("apply", "transcribe-pages", &extra, &f, true).await;
        assert_eq!(code, 1, "{out}{err}");
        assert!(out.contains("exited with code 128"), "{out}");
        assert!(
            !f.calls().contains(&"stop c-old-0".into()),
            "{:?}",
            f.calls()
        );
        // it does not run, so it holds no memory
        assert!(!out.contains("docker rm"), "{out}");
    }
    assert!(begun.elapsed().as_secs() < 20, "{:?}", begun.elapsed());
}

/// The one whose port the hosts file pins.
fn pinned() -> Deployment {
    let f = FleetFile::from_yaml(&std::fs::read_to_string(HOSTS).unwrap()).unwrap();
    let pin = f.pins.iter().find(|p| p.port.is_some()).unwrap();
    let all = derived();
    all.into_iter()
        .find(|d| Some(d.placement.port) == pin.port)
        .unwrap()
}

/// One whose port the placement chooses.
fn unpinned() -> Deployment {
    let pin = pinned().name;
    derived().into_iter().find(|d| d.name != pin).unwrap()
}

/// An on-demand service was moved and its container died on the new machine.
#[tokio::test]
async fn a_second_apply_leaves_the_source_of_an_on_demand_move_whose_target_died() {
    let w = derive_all(
        &["only-qwen".into()],
        HOSTS.as_ref(),
        &[REG.into()],
        ENGINE,
        &[],
    )
    .unwrap();
    let d = &w.placed.deployments[0];
    assert_eq!(d.policy.kind, PolicyKind::OnDemand);
    let target = Fake::with(vec![exited(mc(d, Some("example"), true))]);
    let source = Fake::with(vec![mc(d, Some("example"), true)]);
    let hosts = [("gpu1", &target), ("gpu2", &source)];
    let extra = ["--allow-moves", "--force-leases", "--wait-secs", "1"];
    let (code, out, err) = run_on("apply", "only-qwen", &extra, &hosts, false).await;
    assert_eq!(code, 1, "{out}{err}");
    assert!(source.calls().is_empty(), "{:?}", source.calls());
    // it was started again, and once it answers the source goes
    assert!(target.calls().iter().any(|c| c.starts_with("start")));
    let (code, out, err) = run_on("apply", "only-qwen", &extra, &hosts, true).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(source.calls(), [format!("stop c-{}", d.name)]);
}

/// Without `--allow-moves` the successor stays where it is, so what it replaces stays too.
#[tokio::test]
async fn nothing_is_stopped_when_a_successor_was_skipped() {
    let mut gone = derived().remove(0);
    gone.name = DeploymentName::try_new("old-0").unwrap();
    let mut live = moved();
    let skipped = live[0].deployment.to_string();
    live.push(mc(&gone, Some("example"), true));
    let f = Fake::with(live);
    let (code, out, err) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 1, "{out}{err}");
    assert!(
        err.contains("nothing more was stopped") && err.contains(&skipped),
        "{err}"
    );
    assert!(f.calls().is_empty(), "{:?}", f.calls());
    // the same way past
    let (code, out, _) = apply(&["--force-leases", "--proceed-without", &skipped], &f).await;
    assert_eq!(code, 4, "it was skipped all the same: {out}");
    assert_eq!(f.calls(), ["stop c-old-0"]);
}

/// Nothing to do, and nothing of it answers: that is not worth a failure, but a word.
#[tokio::test]
async fn an_apply_without_changes_says_what_does_not_answer() {
    let f = Fake::with(applied());
    let (code, out, _) = run("apply", "transcribe-pages", &[], &f, false).await;
    // a script has to see it, though this apply had nothing to do
    assert_eq!(code, 4, "{out}");
    let last = out.lines().last().unwrap();
    assert!(last.starts_with("nothing was done; not ready: "), "{out}");
    assert!(
        last.contains("pero-0") && !last.contains("changes nothing"),
        "{out}"
    );
    assert!(out.contains("pero-0 is kept and is not ready"), "{out}");
    assert!(!out.contains("proceed-without"), "{out}");
    let (code, out, _) = run("apply", "transcribe-pages", &[], &f, true).await;
    assert!(code == 0 && !out.contains("not ready"), "{out}");
}

/// The way past a service that stays and will not answer: by its name, and only by that.
#[tokio::test]
async fn an_apply_proceeds_without_a_kept_one_that_is_named() {
    let mut gone = derived().remove(0);
    gone.name = DeploymentName::try_new("old-0").unwrap();
    let mut live = applied();
    live.push(mc(&gone, Some("example"), true));
    let f = Fake::with(live);
    let names: Vec<String> = derived().iter().map(|d| d.name.to_string()).collect();
    let go = async |without: &[String]| {
        let mut extra = vec!["--wait-secs", "1", "--force-leases"];
        extra.extend(without.iter().flat_map(|n| ["--proceed-without", n]));
        run("apply", "transcribe-pages", &extra, &f, false).await
    };
    // all but one: that one still holds it up, and the output has the word for it
    let (code, out, err) = go(&names[1..]).await;
    assert_eq!(code, 1, "{out}{err}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
    assert!(
        out.contains(&format!("--proceed-without {}", names[0])),
        "{out}"
    );
    assert!(
        !out.contains(&format!("--proceed-without {}", names[1])),
        "{out}"
    );
    // a name that keeps nothing up is a mistake, and nothing is done
    let (code, _, err) = go(&["pero-9".into()]).await;
    assert_eq!(code, 1);
    assert!(err.contains("pero-9"), "{err}");
    let (code, _, err) = go(&["old-0".into()]).await;
    assert_eq!(code, 1);
    assert!(err.contains("old-0"), "{err}");
    assert!(f.calls().is_empty());
    let (code, out, err) = go(&names).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(f.calls(), ["stop c-old-0"]);
}

/// The same for a move to another host: there the old one is a second container of the same name.
#[tokio::test]
async fn a_second_apply_of_a_move_leaves_the_source_until_the_target_is_ready() {
    let host2 = Fake::with(applied());
    // where everything belongs now it runs, and does not answer
    let there = Fake::with(applied());
    let hosts = [("gpu1", &there), ("gpu2", &host2)];
    let extra = ["--allow-moves", "--force-leases", "--wait-secs", "1"];
    let (code, out, err) = run_on("apply", "transcribe-pages", &extra, &hosts, false).await;
    assert_eq!(code, 1, "{out}{err}");
    assert!(host2.calls().is_empty(), "{:?}", host2.calls());
    let (code, out, err) = run_on("apply", "transcribe-pages", &extra, &hosts, true).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(host2.calls().len(), applied().len());
    assert!(there.calls().is_empty(), "{:?}", there.calls());
}

/// Nothing is to be stopped: what is kept is not asked, and an apply without a change is as quick as before.
#[tokio::test]
async fn an_apply_that_stops_nothing_does_not_wait_for_what_it_keeps() {
    let f = Fake::with(applied());
    let (code, out, err) = run(
        "apply",
        "transcribe-pages",
        &["--wait-secs", "1"],
        &f,
        false,
    )
    .await;
    assert_eq!((code, err.as_str()), (4, ""), "{out}");
    assert!(f.calls().is_empty());
}

fn moved() -> Vec<ManagedContainer> {
    let mut live = applied();
    let mut d = derived().remove(0);
    d.placement.port = Port::try_new(9999).unwrap();
    live[0] = mc(&d, Some("example"), true);
    live
}

#[tokio::test]
async fn move_is_skipped_without_allow_moves_and_done_with_it() {
    let f = Fake::with(moved());
    let (code, out, _) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 4);
    assert!(out.contains("needs --allow-moves"), "{out}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
    let (code, out, _) = apply(&["--allow-moves", "--force-leases"], &f).await;
    assert_eq!(code, 0, "{out}");
    let c = f.calls();
    assert!(
        pos(&c, &format!("stop c-{}", derived()[0].name))
            < pos(&c, &format!("start archaic-deploy-{}", derived()[0].name))
    );
}

#[tokio::test]
async fn adopt_recreates_with_labels_under_allow_moves() {
    let d = derived();
    let mut live = applied();
    live[0] = mc(&d[0], None, false);
    let f = Fake::with(live);
    let (code, _, _) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 4);
    assert!(f.calls().is_empty());
    let (code, out, _) = apply(&["--allow-moves", "--force-leases"], &f).await;
    assert_eq!(code, 0, "{out}");
    let c = f
        .containers()
        .into_iter()
        .find(|c| c.deployment == d[0].name)
        .unwrap();
    assert_eq!(c.labels[LABEL_FLEET], "example");
    assert!(c.labels.contains_key(LABEL_SPEC_HASH));
}

/// A server whose n-th answer to the deployments listing is `rounds[n]` (the last repeats).
async fn serve(rounds: Vec<Vec<(String, u32)>>) -> (String, String) {
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = axum::Router::new().route(
        "/v1/deployments",
        axum::routing::get(move || {
            let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let rows: Vec<_> = rounds[i.min(rounds.len() - 1)]
                .iter()
                .map(|(name, leases)| {
                    json!({"name": name, "service": "pero", "state": "ready", "url": null,
                    "started_at": null, "last_failure": null, "gpu_memory_mib": null,
                    "last_used": null, "restarts": 0, "host": "gpu1", "leases": leases})
                })
                .collect();
            async move { axum::Json(rows) }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let key = std::env::temp_dir().join(format!(
        "adeploy-apply-key-{}-{}",
        std::process::id(),
        url.rsplit(':').next().unwrap()
    ));
    std::fs::write(&key, "k\n").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    (url, key.to_str().unwrap().to_string())
}

#[tokio::test]
async fn a_deployment_the_server_manages_is_not_changed() {
    let d = derived();
    let name = d[0].name.to_string();
    let (url, k) = serve(vec![vec![(name.clone(), 2)]]).await;
    let mut live = applied();
    live[0]
        .labels
        .insert(LABEL_SPEC_HASH.into(), "stale".into());
    let f = Fake::with(live);
    for extra in [vec![], vec!["--force-leases"]] {
        let mut a = vec!["--server", url.as_str(), "--key-file", k.as_str()];
        a.extend(extra);
        let (code, _, err) = apply(&a, &f).await;
        assert_eq!(code, 1);
        assert!(
            err.contains(&format!("a running server manages {name}: stop it first")),
            "{err}"
        );
        assert!(f.calls().is_empty());
    }
}

#[tokio::test]
async fn a_lease_that_appears_before_the_delete_skips_it() {
    let d = derived();
    let mut gone = d[0].clone();
    gone.name = DeploymentName::try_new("old-0").unwrap();
    let mut live = applied();
    live.push(mc(&gone, Some("example"), true));
    let (url, k) = serve(vec![vec![], vec![("old-0".into(), 1)]]).await;
    let f = Fake::with(live);
    let (code, out, _) = apply(&["--server", &url, "--key-file", &k], &f).await;
    assert_eq!(code, 4, "{out}");
    assert!(
        out.contains("skipped stopping old-0: 1 lease(s) appeared"),
        "{out}"
    );
    assert!(f.calls().is_empty(), "{:?}", f.calls());
}

#[tokio::test]
async fn on_demand_creates_are_left_and_on_demand_replacements_restart() {
    let f = Fake::with(vec![]);
    let (code, out, err) = run("apply", "only-qwen", &["--wait-secs", "5"], &f, true).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.contains("left to start on demand"), "{out}");
    assert!(f.calls().is_empty());
    // Running but stale: replaced, then started again.
    let w = derive_all(
        &["only-qwen".into()],
        HOSTS.as_ref(),
        &[REG.into()],
        ENGINE,
        &[],
    )
    .unwrap()
    .placed
    .deployments;
    let mut c = mc(&w[0], Some("example"), true);
    c.labels.insert(LABEL_SPEC_HASH.into(), "stale".into());
    let f = Fake::with(vec![c]);
    let (code, out, _) = run(
        "apply",
        "only-qwen",
        &[
            "--force-leases",
            "--wait-secs",
            "5",
            "--stop-first",
            w[0].name.as_ref(),
        ],
        &f,
        true,
    )
    .await;
    assert_eq!(code, 0, "{out}");
    assert_eq!(f.calls().len(), 2, "{:?}", f.calls());
}

#[tokio::test]
async fn foreign_and_other_fleet_containers_are_never_stopped() {
    let d = derived();
    let mut gone = d[0].clone();
    gone.name = DeploymentName::try_new("old-0").unwrap();
    let mut live = applied();
    live.push(stray("stray", "other"));
    live.push(stray("unowned", "x"));
    live.last_mut().unwrap().labels.clear();
    live.push(mc(&gone, Some("example"), true));
    let f = Fake::with(live);
    let (code, out, _) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 0, "{out}");
    assert_eq!(f.calls(), vec!["stop c-old-0".to_string()]);
}

#[tokio::test]
async fn create_colliding_with_a_foreign_container_is_refused() {
    let d = derived();
    let mut other = stray(d[0].name.as_ref(), "other");
    other.id = ContainerId("c-theirs".into());
    let f = Fake::with(vec![other]);
    let (code, _, err) = apply(&[], &f).await;
    assert_eq!(code, 1);
    assert!(err.contains("foreign container c-theirs"), "{err}");
    assert!(f.calls().is_empty());
    // Same host:port under another name.
    let mut other = stray("elsewhere", "other");
    other.port = Some(d[0].placement.port.into_inner());
    let f = Fake::with(vec![other]);
    let (code, _, err) = apply(&[], &f).await;
    assert_eq!(code, 1);
    assert!(err.contains("foreign container"), "{err}");
    assert!(f.calls().is_empty());
}

#[tokio::test]
async fn stale_saved_plan_is_refused() {
    let p = std::env::temp_dir().join(format!("adeploy-apply-plan-{}.json", std::process::id()));
    let ps = p.to_str().unwrap();
    let f = Fake::with(vec![]);
    let (code, _, _) = run("plan", "transcribe-pages", &["--out", ps], &f, true).await;
    assert_eq!(code, 3);
    // Live changed.
    let g = Fake::with(vec![stray("old-0", "example")]);
    let (code, _, err) = apply(&["--plan", ps], &g).await;
    assert_eq!(
        (code, err.contains("plan is stale: live state changed")),
        (1, true),
        "{err}"
    );
    assert!(g.calls().is_empty());
    // Same hashes, different items.
    let mut saved: Plan = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    saved.items[0].reason = "edited".into();
    let q = p.with_extension("edited");
    std::fs::write(&q, serde_json::to_string(&saved).unwrap()).unwrap();
    let (code, _, err) = apply(&["--plan", q.to_str().unwrap()], &f).await;
    std::fs::remove_file(&q).unwrap();
    assert_eq!(
        (code, err.contains("the planned items differ")),
        (1, true),
        "{err}"
    );
    // Derived changed.
    let (code, _, err) = run("apply", "only-qwen", &["--plan", ps], &f, true).await;
    assert_eq!(
        (code, err.contains("plan is stale: derived state changed")),
        (1, true),
        "{err}"
    );
    assert!(f.calls().is_empty());
    // Unchanged: applies.
    let (code, out, _) = apply(&["--plan", ps], &f).await;
    std::fs::remove_file(&p).unwrap();
    assert_eq!(code, 0, "{out}");
    assert!(!f.calls().is_empty());
}

#[tokio::test]
async fn apply_then_plan_is_no_changes() {
    let f = Fake::with(vec![]);
    let (code, out, _) = apply(&[], &f).await;
    assert_eq!(code, 0, "{out}");
    let (code, out, err) = run("plan", "transcribe-pages", &[], &f, true).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.contains("no changes"), "{out}");
}

#[tokio::test]
async fn unknown_lease_counts_refuse_every_non_create_item() {
    let mut live = applied();
    live[0]
        .labels
        .insert(LABEL_SPEC_HASH.into(), "stale".into());
    let f = Fake::with(live);
    let (code, _, err) = apply(&[], &f).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("lease counts unknown: run with --server or --force-leases")
            && err.contains(derived()[0].name.as_ref() as &str),
        "{err}"
    );
    assert!(f.calls().is_empty());
}

#[tokio::test]
async fn move_to_another_host_starts_first_and_stops_the_old_one_after() {
    let d = derived();
    let log: Log = Arc::default();
    let old = Fake::tagged(vec![mc(&d[0], Some("example"), true)], "gpu2", &log);
    let mut live = applied();
    live.remove(0);
    let new = Fake::tagged(live, "gpu1", &log);
    let (code, out, err) = run_on(
        "apply",
        "transcribe-pages",
        &["--allow-moves", "--force-leases", "--wait-secs", "5"],
        &[("gpu1", &new), ("gpu2", &old)],
        true,
    )
    .await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    let l = log.lock().unwrap().clone();
    assert!(
        pos(&l, &format!("gpu1 start archaic-deploy-{}", d[0].name))
            < pos(&l, &format!("gpu2 stop c-{}", d[0].name)),
        "{l:?}"
    );
    // The replacement never became ready: the old container stays.
    let log: Log = Arc::default();
    let old = Fake::tagged(vec![mc(&d[0], Some("example"), true)], "gpu2", &log);
    let new = Fake::tagged(vec![], "gpu1", &log);
    let (code, _, _) = run_on(
        "apply",
        "transcribe-pages",
        &["--allow-moves", "--force-leases", "--wait-secs", "1"],
        &[("gpu1", &new), ("gpu2", &old)],
        false,
    )
    .await;
    assert_eq!(code, 1);
    assert!(old.calls().is_empty(), "{:?}", old.calls());
}

/// Not ready for its first probes, then ready: the wait sees "starting" before "ready".
struct SlowProbe {
    /// So many answers are not good yet: not a time, which is over before the first question on a busy machine.
    slow: std::sync::atomic::AtomicUsize,
    /// The hosts' own log: here goes the first good answer, among what the hosts were told to do.
    log: Log,
}

#[async_trait]
impl Probe for SlowProbe {
    async fn probe(&self, u: &Url, k: ServiceKind) -> Observed {
        let one = std::sync::atomic::Ordering::SeqCst;
        if self.slow.try_update(one, one, |n| n.checked_sub(1)).is_ok() {
            return Observed::default();
        }
        {
            let mut log = self.log.lock().unwrap();
            if !log.iter().any(|l| l == "answered") {
                log.push("answered".into());
            }
        }
        Probing(true).probe(u, k).await
    }
}

/// Records, for every write, whether the old host had been told to stop by then.
struct Tap {
    log: Log,
    lines: Arc<Mutex<Vec<(String, bool)>>>,
}

impl std::io::Write for Tap {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let stopped = self
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("gpu2 stop"));
        for l in String::from_utf8_lossy(b).lines().filter(|l| !l.is_empty()) {
            self.lines.lock().unwrap().push((l.to_string(), stopped));
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn apply_prints_each_line_as_it_happens_and_stops_the_old_one_after_ready() {
    let d = derived();
    let log: Log = Arc::default();
    let old = Fake::tagged(vec![mc(&d[0], Some("example"), true)], "gpu2", &log);
    let mut live = applied();
    live.remove(0);
    let new = Fake::tagged(live, "gpu1", &log);
    let mut args = recipe_set("transcribe-pages", &["--allow-moves", "--force-leases"]);
    args[3] = "apply".into();
    let hosts: BTreeMap<HostName, Arc<dyn Host>> = [("gpu1", &new), ("gpu2", &old)]
        .iter()
        .map(|(n, f)| {
            (
                HostName::try_new(*n).unwrap(),
                Arc::clone(f) as Arc<dyn Host>,
            )
        })
        .collect();
    let lines = Arc::default();
    let mut tap = Tap {
        log: log.clone(),
        lines: Arc::clone(&lines),
    };
    let mut err = vec![];
    let code = run_with_probe(
        args,
        Some(hosts),
        Some(Arc::new(SlowProbe {
            slow: 3.into(),
            log: log.clone(),
        })),
        &mut tap,
        &mut err,
    )
    .await;
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    let lines: Vec<(String, bool)> = lines.lock().unwrap().clone();
    let at = |what: &str| {
        lines
            .iter()
            .position(|(l, _)| l.contains(what))
            .unwrap_or_else(|| panic!("{what} in {lines:?}"))
    };
    let name = d[0].name.to_string();
    let (starting, ready, stopped) = (
        at(&format!("{name}: starting")),
        at(&format!("{name}: ready")),
        at(&format!("stopped {name}")),
    );
    assert!(starting < ready && ready < stopped, "{lines:?}");
    // Live: when "starting" was written the old container was still running.
    assert!(!lines[starting].1 && lines[stopped].1, "{lines:?}");
    let l = log.lock().unwrap().clone();
    let first = |w: &str| l.iter().position(|c| c.starts_with(w)).unwrap();
    // It is stopped only when the new one has answered. That stands in the hosts' log and not in the lines: the one who writes them
    // and the one who stops take turns, so the line "ready" can come after the stop that it allowed.
    let (start, answered) = (first("gpu1 start"), first("answered"));
    assert!(start < answered && answered < first("gpu2 stop"), "{l:?}");
}

#[tokio::test]
async fn update_that_fails_to_start_says_it_is_down() {
    let d = derived();
    let mut live = applied();
    live[0]
        .labels
        .insert(LABEL_SPEC_HASH.into(), "stale".into());
    let f = Fake::failing(live, true, None);
    let (code, out, err) = apply(&["--force-leases", "--stop-first", d[0].name.as_ref()], &f).await;
    assert_eq!(code, 1);
    assert!(out.contains(&format!("{} is down: ", d[0].name)), "{out}");
    assert!(err.contains("no space left"), "{err}");
}

#[tokio::test]
async fn adopt_stops_the_exact_container_the_plan_matched() {
    let d = derived();
    let mut first = mc(&d[0], None, false);
    first.id = ContainerId("c-first".into());
    first.deployment = DeploymentName::try_new("aaa").unwrap();
    first.image = "other-image".into();
    let second = mc(&d[0], None, false);
    let mut live = applied();
    live[0] = second;
    live.insert(0, first);
    let f = Fake::with(live);
    let (_, out, _) = run("plan", "transcribe-pages", &["--json"], &f, true).await;
    let p: Plan = serde_json::from_str(&out).unwrap();
    let it = p.items.iter().find(|i| i.name == d[0].name).unwrap();
    assert_eq!(it.container, Some(ContainerId(format!("c-{}", d[0].name))));
    // The other container shares the port, so the start is refused and nothing is stopped.
    let (code, _, err) = apply(&["--allow-moves", "--force-leases"], &f).await;
    assert_eq!(code, 1);
    assert!(err.contains("foreign container c-first"), "{err}");
    assert!(f.calls().is_empty());
}

#[tokio::test]
async fn a_container_named_like_ours_is_foreign_whatever_its_label() {
    let d = derived();
    let mut other = stray("elsewhere", "other");
    other.name = container_spec(&d[0], None).unwrap().name;
    let f = Fake::with(vec![other]);
    let (code, _, err) = apply(&[], &f).await;
    assert_eq!(code, 1);
    assert!(err.contains("foreign container c-elsewhere"), "{err}");
    assert!(f.calls().is_empty());
}

#[tokio::test]
async fn a_failed_stop_names_what_is_already_down() {
    let d = derived();
    let mut live = applied();
    for n in ["old-0", "old-1"] {
        let mut g = d[0].clone();
        g.name = DeploymentName::try_new(n).unwrap();
        live.push(mc(&g, Some("example"), true));
    }
    let f = Fake::failing(live, false, Some("c-old-1"));
    let (code, _, err) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 1);
    assert!(err.contains("already stopped and down: old-0"), "{err}");
}

/// A hand-started container: only the deployment label, as in a pre-fleet file.
fn legacy(d: &Deployment) -> ManagedContainer {
    let mut c = mc(d, None, false);
    c.labels.retain(|k, _| k == LABEL_DEPLOYMENT);
    c
}

#[tokio::test]
async fn legacy_fleet_two_applies() {
    let d = derived();
    let f = Fake::with(d.iter().map(legacy).collect());
    let (code, out, _) = run("plan", "transcribe-pages", &[], &f, true).await;
    assert_eq!(code, 3, "{out}");
    assert_eq!(out.matches("adopt ").count(), d.len(), "{out}");
    assert!(out.contains("no spec-hash label; recreated with labels on apply --allow-moves"));
    let (code, out, _) = apply(&["--allow-moves", "--force-leases"], &f).await;
    assert_eq!(code, 0, "{out}");
    for c in f.containers() {
        assert_eq!(c.labels[LABEL_FLEET], "example");
        assert!(c.labels.contains_key(LABEL_SPEC_HASH));
    }
    let (code, out, _) = run("plan", "transcribe-pages", &[], &f, true).await;
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("no changes"), "{out}");
}

#[tokio::test]
async fn legacy_container_with_no_match_is_foreign_not_deleted() {
    let mut live = applied();
    let mut odd = legacy(&derived()[0]);
    odd.name = "hand-made".into();
    odd.id = ContainerId("c-odd".into());
    odd.deployment = DeploymentName::try_new("odd").unwrap();
    odd.image = "other:1".into();
    odd.port = Some(9999);
    live.push(odd);
    let f = Fake::with(live);
    let (_, out, _) = run("plan", "transcribe-pages", &[], &f, true).await;
    assert!(out.contains("foreign: odd on gpu1 (c-odd)"), "{out}");
    let (code, out, _) = apply(&["--allow-moves", "--force-leases"], &f).await;
    assert_eq!(code, 0, "{out}");
    assert!(f.containers().iter().any(|c| c.id.0 == "c-odd"));
    assert!(f.calls().is_empty(), "{:?}", f.calls());
}

/// A move that was carried out is its own successor: its source goes, whatever else is not ready.
#[tokio::test]
async fn a_move_stops_its_own_source_though_another_that_stays_is_dead() {
    let mut there = applied();
    let moving = there.remove(0);
    let name = moving.deployment.to_string();
    let last = there.pop().unwrap();
    let dead = last.deployment.to_string();
    // somebody else has its port, so it cannot start
    let mut thief = stray("thief", "other");
    thief.port = last.port;
    there.extend([exited(last), thief]);
    let mut gone = derived().remove(0);
    gone.name = DeploymentName::try_new("old-0").unwrap();
    gone.placement.port = Port::try_new(8399).unwrap();
    there.push(mc(&gone, Some("example"), true));
    let (new, old) = (Fake::with(there), Fake::with(vec![moving]));
    let hosts = [("gpu1", &new), ("gpu2", &old)];
    let extra = ["--allow-moves", "--force-leases", "--wait-secs", "1"];
    let (code, out, err) = run_on("apply", "transcribe-pages", &extra, &hosts, true).await;
    assert_eq!(old.calls(), [format!("stop c-{name}")], "{out}{err}");
    // and the deletion, whose successor nobody knows, waits for all of them
    assert_eq!(code, 1, "{out}{err}");
    let started = [&dead, &name].map(|n| format!("start archaic-deploy-{n}"));
    assert_eq!(new.calls(), started);
}

/// The file a server is started on names the port that is in use, and says so when nobody looked.
#[tokio::test]
async fn render_asks_the_machines_only_when_told_to() {
    let own = unpinned();
    let mut live = applied();
    let c = live.iter_mut().find(|c| c.deployment == own.name).unwrap();
    // it runs as it should, on another port than an empty machine would give it
    let mut there = own.clone();
    there.placement.port = Port::try_new(8350).unwrap();
    *c = mc(&there, Some("example"), true);
    let port = 8350;
    let f = Fake::with(live);
    let at = |yaml: &str| {
        let d = DeploymentsFile::from_yaml(yaml).unwrap();
        let d = d.deployments.into_iter().find(|d| d.name == own.name);
        d.unwrap().placement.port.into_inner()
    };
    let (code, out, err) = run("render", "transcribe-pages", &["--live"], &f, true).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(at(&out), port, "{out}");
    assert!(!out.contains('#'), "{out}");
    let (_, out, _) = run("render", "transcribe-pages", &[], &f, true).await;
    assert!(
        out.starts_with("# Derived without asking the machines"),
        "{out}"
    );
    assert_eq!(at(&out), own.placement.port.into_inner());
    assert!(f.calls().is_empty());
}

/// The server starts it again by itself: an apply beside it is not refused, and does not start it too.
#[tokio::test]
async fn a_dead_one_that_the_server_manages_is_left_to_it() {
    let mut live = applied();
    let new = live.remove(0).deployment;
    let last = live.pop().unwrap();
    let dead = last.deployment.to_string();
    live.push(exited(last));
    let f = Fake::with(live);
    let (url, k) = serve(vec![vec![(dead, 0)]]).await;
    let server = ["--server", url.as_str(), "--key-file", k.as_str()];
    let (code, out, err) = apply(&server, &f).await;
    assert_eq!(code, 4, "{out}{err}");
    assert_eq!(f.calls(), [format!("start archaic-deploy-{new}")]);
}

/// What `applied` has, its last one dead, on a host that is otherwise as `f` says.
fn with_a_dead_one(f: Fake) -> (Arc<Fake>, String) {
    let mut live = applied();
    let last = live.pop().unwrap();
    let name = last.deployment.to_string();
    live.push(exited(last));
    let st = made((live, vec![]));
    (Arc::new(Fake { st, ..f }), name)
}

/// It would take the memory of what works there.
#[tokio::test]
async fn a_dead_one_is_not_started_on_a_card_that_is_full() {
    let (f, name) = with_a_dead_one(Fake {
        taken: 49_000,
        ..Fake::default()
    });
    let (code, out, err) = apply(&[], &f).await;
    assert_eq!(code, 1, "{out}{err}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
    assert!(out.contains(&format!("{name}: failed")), "{out}");
    // the last word is why it was not started, and not how its old container ended
    let last = err.trim().lines().last().unwrap();
    assert!(last.contains("MiB"), "{out}{err}");
}

#[tokio::test]
async fn a_dead_one_that_another_apply_started_first_is_fine() {
    let (f, _) = with_a_dead_one(Fake {
        beaten: true,
        ..Fake::default()
    });
    let (code, out, err) = apply(&[], &f).await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        !format!("{out}{err}").contains("already in use"),
        "{out}{err}"
    );
    assert!(!out.contains("failed"), "{out}");
    assert!(out.contains("another apply"), "{out}");
}

/// It has no port while it does not run, whatever its settings say.
#[tokio::test]
async fn a_stopped_foreign_container_blocks_no_port() {
    let mut live = applied();
    let new = live.remove(0);
    let mut other = stray("other-0", "other");
    other.port = new.port;
    live.push(exited(other.clone()));
    let f = Fake::with(live.clone());
    let (code, out, err) = apply(&[], &f).await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(!out.contains("conflicts with"), "{out}");
    // one that runs does
    live.pop();
    live.push(other);
    let f = Fake::with(live);
    let (code, _, err) = apply(&[], &f).await;
    assert_eq!(code, 1);
    assert!(err.contains("collides with foreign"), "{err}");
}

/// One of `applied` with another content than the plan's, on the port it has: a card with room for two of it.
fn with_an_old_one() -> (Vec<ManagedContainer>, String) {
    let own = derived()
        .into_iter()
        .find(|d| d.name.as_ref().starts_with("pero-"))
        .unwrap();
    let live = derive_all(
        &["transcribe-pages".into()],
        HOSTS.as_ref(),
        &[REG.into(), SCRATCH.into()],
        ENGINE,
        &[],
    );
    let mut live: Vec<_> = live
        .unwrap()
        .placed
        .deployments
        .iter()
        .map(|d| mc(d, Some("example"), true))
        .collect();
    let c = live.iter_mut().find(|c| c.deployment == own.name).unwrap();
    c.labels
        .insert(LABEL_SPEC_HASH.into(), "of another content".into());
    // as containers were called before the digits
    c.name = format!("archaic-deploy-{}", own.name);
    (live, own.name.to_string())
}

/// `apply` and `plan` with a catalogue in which pero's folder is scratch.
async fn scratch(cmd: &str, extra: &[&str], f: &Arc<Fake>, ready: bool) -> (i32, String, String) {
    let extra = [&["--catalogue", SCRATCH], extra].concat();
    run(cmd, "transcribe-pages", &extra, f, ready).await
}

#[tokio::test]
async fn a_change_runs_beside_the_old_one_until_it_is_ready() {
    let (live, name) = with_an_old_one();
    let old = live
        .iter()
        .find(|c| c.deployment.as_ref() == name)
        .unwrap()
        .clone();
    let f = Fake::with(live.clone());
    let (code, out, _) = scratch("plan", &[], &f, true).await;
    assert_eq!(code, 3);
    assert!(
        out.contains("the old one works until the new one is ready"),
        "{out}"
    );
    let (code, out, err) = scratch("apply", &["--force-leases"], &f, true).await;
    assert_eq!(code, 0, "{out}{err}");
    let calls = [
        format!("start archaic-deploy-{name}"),
        format!("stop {}", old.id.0),
    ];
    assert_eq!(f.calls(), calls);
    let there = f.containers();
    let new: Vec<_> = there
        .iter()
        .filter(|c| c.deployment.as_ref() == name)
        .collect();
    assert_eq!(new.len(), 1);
    assert_ne!((new[0].port, &new[0].name), (old.port, &old.name));
    // and there it stays
    let (code, out, _) = scratch("apply", &["--force-leases"], &f, true).await;
    assert_eq!((code, f.calls().len()), (0, 2), "{out}");
}

#[tokio::test]
async fn a_change_that_does_not_get_ready_leaves_the_old_one_working() {
    let (live, name) = with_an_old_one();
    let f = Fake::with(live);
    let extra = ["--force-leases", "--wait-secs", "1"];
    let (code, out, err) = scratch("apply", &extra, &f, false).await;
    assert_eq!(code, 1, "{out}{err}");
    let start = format!("start archaic-deploy-{name}");
    assert_eq!(f.calls(), std::slice::from_ref(&start));
    assert!(!out.contains("is down"), "{out}");
    // the next one goes on with the one that loads, and starts no third
    let (code, out, err) = scratch("apply", &extra, &f, false).await;
    assert_eq!(code, 1, "{out}{err}");
    assert_eq!(f.calls(), std::slice::from_ref(&start));
    let (code, out, err) = scratch("apply", &["--force-leases"], &f, true).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(f.calls(), [start, format!("stop c-{name}")]);
}

#[tokio::test]
async fn without_room_nothing_stops_unless_it_is_confirmed_by_name() {
    let own = pinned();
    let mut live = applied();
    let c = live.iter_mut().find(|c| c.deployment == own.name).unwrap();
    c.labels
        .insert(LABEL_SPEC_HASH.into(), "of another content".into());
    let f = Fake::with(live);
    let (_, out, _) = run("plan", "transcribe-pages", &[], &f, true).await;
    let way = format!("--stop-first {}", own.name);
    assert!(out.contains("it is pinned") && out.contains(&way), "{out}");
    let (code, out, _) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 4, "{out}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
    // it can go on, whatever else is refused, and the last line says with what
    let lost = ["--recipes", "lost", "--force-leases"];
    let (code, out, _) = run("apply", "transcribe-pages", &lost, &f, true).await;
    let last = out.lines().last().unwrap();
    let flag = format!("; can go on: {} ({way})", own.name);
    assert!(
        code == 4 && last.contains("; refused: lost") && last.ends_with(&flag),
        "{out}"
    );
    // a name of which nothing is replaced is a mistake
    let other = unpinned().name.to_string();
    let (code, _, err) = apply(&["--force-leases", "--stop-first", &other], &f).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("nothing was changed") && f.calls().is_empty(),
        "{err}"
    );
    let first = ["--force-leases", "--stop-first", own.name.as_ref()];
    let (code, out, err) = apply(&first, &f).await;
    assert_eq!(code, 0, "{out}{err}");
    let calls = [
        format!("stop c-{}", own.name),
        format!("start archaic-deploy-{}", own.name),
    ];
    assert_eq!(f.calls(), calls);
}

/// The operator may know a reason that the plan does not see.
#[tokio::test]
async fn the_old_one_stops_first_when_asked_though_both_would_fit() {
    let (live, name) = with_an_old_one();
    let f = Fake::with(live);
    let extra = ["--force-leases", "--stop-first", name.as_str()];
    let (code, out, err) = scratch("apply", &extra, &f, true).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(
        f.calls(),
        [
            format!("stop c-{name}"),
            format!("start archaic-deploy-{name}")
        ]
    );
}

/// What can be known beforehand is asked before the old one stops.
#[tokio::test]
async fn nothing_stops_for_what_cannot_start() {
    let (live, name) = with_an_old_one();
    let old = format!("c-{name}");
    let extra = ["--force-leases", "--stop-first", name.as_str()];
    let host = |holders: &[(&str, u64)], refuses| {
        let holders: Vec<_> = holders.iter().map(|(c, m)| (c.to_string(), *m)).collect();
        Arc::new(Fake {
            st: made((live.clone(), vec![])),
            taken: holders.iter().map(|h| h.1).sum(),
            holders,
            refuses,
            ..Fake::default()
        })
    };
    // somebody else has nearly all of the card, and the old one little of it
    for (f, why) in [
        (
            host(&[("", 48000), (&old, 1000)], false),
            "without the old containers",
        ),
        (host(&[], true), "update the agent"),
    ] {
        let (code, out, err) = scratch("apply", &extra, &f, true).await;
        assert_eq!(code, 1, "{out}{err}");
        assert!(
            err.contains(why) && err.contains("nothing was stopped"),
            "{err}"
        );
        assert!(f.calls().is_empty(), "{:?}", f.calls());
    }
}

/// A dead container of a version before the digits is brought back under its new name, once, and does not stay in the way.
#[tokio::test]
async fn a_dead_one_of_before_comes_back_once() {
    let mut live = applied();
    let own = pinned();
    let c = live.iter_mut().find(|c| c.deployment == own.name).unwrap();
    c.name = format!("archaic-deploy-{}", own.name);
    c.state = ContainerState::Exited { code: 137 };
    let f = Fake::with(live);
    let (code, out, err) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 0, "{out}{err}");
    let calls = [
        format!("stop c-{}", own.name),
        format!("start archaic-deploy-{}", own.name),
    ];
    assert_eq!(f.calls(), calls);
    let (code, out, err) = apply(&["--force-leases"], &f).await;
    assert_eq!((code, f.calls().len()), (0, 2), "{out}{err}");
}

/// Its log is all that says why it died, so it stays when the new one could not start.
#[tokio::test]
async fn a_dead_one_stays_when_its_image_is_gone() {
    let mut live = applied();
    let own = pinned();
    let c = live.iter_mut().find(|c| c.deployment == own.name).unwrap();
    c.name = format!("archaic-deploy-{}", own.name);
    c.state = ContainerState::Exited { code: 137 };
    let f = Arc::new(Fake {
        st: made((live, vec![])),
        refuses: true,
        ..Fake::default()
    });
    let (code, out, err) = apply(&["--force-leases"], &f).await;
    assert_eq!(code, 1, "{out}{err}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
}

/// One recipe that the catalogue cannot serve: it stands at the top, the others get what they need, and nothing is deleted.
#[tokio::test]
async fn a_refused_recipe_stands_at_the_top_and_stops_no_other() {
    // `tatr` runs for the refused one, and `stray` for nobody; `pero` is missing
    let mut live = applied();
    live.retain(|c| !c.deployment.as_ref().starts_with("pero"));
    live.extend(["tatr-0", "stray-0"].map(|n| {
        let mut c = stray(n, "example");
        c.port = None;
        c
    }));
    let f = Fake::with(live);
    let both = ["--recipes", "lost"];
    let (code, out, err) = run("plan", "transcribe-pages", &both, &f, true).await;
    assert_eq!(code, 4, "{out}{err}");
    let mut lines = out.lines();
    let top = lines.next().unwrap();
    assert!(
        top.starts_with("REFUSED recipe lost: model org/none is not in the catalogue"),
        "{out}"
    );
    assert!(
        lines
            .next()
            .unwrap()
            .contains("left as it is, as this recipe needs it: tatr-0"),
        "{out}"
    );
    assert!(!out.contains("delete  tatr"), "{out}");
    let extra = ["--recipes", "lost", "--force-leases", "--wait-secs", "5"];
    let (code, out, err) = run("apply", "transcribe-pages", &extra, &f, true).await;
    assert_eq!(code, 4, "{out}{err}");
    assert!(out.starts_with("REFUSED recipe lost"), "{out}");
    assert!(
        out.contains("skipped stray-0: stays as long as a recipe is refused (lost)"),
        "{out}"
    );
    let last = out.lines().last().unwrap();
    assert!(
        last.starts_with(
            "done, but for what was left alone; refused: lost; to apply again changes nothing until"
        ),
        "{out}"
    );
    let calls = f.calls();
    assert!(
        !calls.is_empty()
            && calls
                .iter()
                .all(|c| c.starts_with("start archaic-deploy-pero-")),
        "{calls:?}"
    );
    // the same again: nothing is done, and it says so
    let before = f.calls();
    let (code, out, err) = run("apply", "transcribe-pages", &extra, &f, true).await;
    assert_eq!(code, 4, "{out}{err}");
    assert_eq!(f.calls(), before);
    let last = out.lines().last().unwrap();
    assert!(
        last.starts_with("nothing was done; refused: lost; to apply again changes nothing until"),
        "{out}"
    );
    // left out by its name nothing of it counts, as ever
    let (code, out, err) = run(
        "apply",
        "transcribe-pages",
        &["--force-leases", "--wait-secs", "5"],
        &f,
        true,
    )
    .await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        f.calls().contains(&"stop c-stray-0".to_owned()),
        "{:?}",
        f.calls()
    );
    // a file has no place to say it: none is written
    let (code, out, err) = run("render", "transcribe-pages", &both, &f, true).await;
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.contains("recipe lost: model org/none"), "{err}");
}

/// Nothing is there to be deleted, and everything else is done: a recipe is still refused, so it is a 4. What waits for a place is
/// not said to be kept and dead.
#[tokio::test]
async fn a_refused_recipe_is_a_4_also_when_all_else_is_done() {
    let lost = ["--recipes", "lost", "--force-leases", "--wait-secs", "5"];
    let f = Fake::with(applied());
    let (code, out, err) = run("apply", "transcribe-pages", &lost, &f, true).await;
    assert_eq!(code, 4, "{out}{err}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
    assert!(
        out.lines().last().unwrap().starts_with("nothing was done"),
        "{out}"
    );
    // the language model is missing, and a stray one has the card
    let mut live = applied();
    live.retain(|c| !c.deployment.as_ref().starts_with("vllm"));
    let mut other = stray("stray-0", "example");
    other.port = None;
    live.push(other);
    let f = Arc::new(Fake {
        st: made((live, vec![])),
        taken: 48000,
        ..Fake::default()
    });
    let (code, out, err) = run("apply", "transcribe-pages", &lost, &f, true).await;
    assert_eq!(code, 4, "{out}{err}");
    assert!(
        out.contains("WAITS vllm-") && out.contains("while stray-0 stays"),
        "{out}"
    );
    assert!(!out.contains("is kept and is not ready"), "{out}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
}

/// What only the refused recipe needs and what is dead is not started for it.
#[tokio::test]
async fn a_dead_one_of_a_refused_recipe_is_not_started() {
    let mut live = applied();
    let mut dead = stray("tatr-0", "example");
    dead.state = ContainerState::Exited { code: 1 };
    dead.port = None;
    live.push(dead);
    let f = Fake::with(live);
    let lost = ["--recipes", "lost", "--force-leases", "--wait-secs", "5"];
    let (code, out, err) = run("apply", "transcribe-pages", &lost, &f, true).await;
    assert_eq!(code, 4, "{out}{err}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
}

/// Nobody took the function away on purpose: only its entry is missing. It runs on, and the plan says so before anything else.
#[tokio::test]
async fn a_function_without_an_entry_runs_on_and_is_named() {
    let mut live = applied();
    let mut c = stray("glue-gone-1-0-0-0", "example");
    c.port = None;
    live.push(c);
    let f = Fake::with(live);
    let (code, out, err) = run("plan", "transcribe-pages", &[], &f, true).await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.starts_with("WITHOUT ENTRY glue-gone-1-0-0-0"), "{out}");
    let (code, out, err) = run("apply", "transcribe-pages", &["--force-leases"], &f, true).await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(f.calls().is_empty(), "{:?}", f.calls());
}

/// Beside a refused recipe a dead container is brought back: something was done, and the last line says so.
#[tokio::test]
async fn to_bring_a_dead_one_back_is_to_do_something() {
    let mut live = applied();
    live.iter_mut()
        .find(|c| c.deployment.as_ref().starts_with("pero"))
        .unwrap()
        .state = ContainerState::Exited { code: 1 };
    let f = Fake::with(live);
    let lost = ["--recipes", "lost", "--force-leases", "--wait-secs", "5"];
    let (code, out, err) = run("apply", "transcribe-pages", &lost, &f, true).await;
    let last = out.lines().last().unwrap();
    assert!(code == 4 && last.starts_with("done, but"), "{out}{err}");
    let (_, out, _) = run("apply", "transcribe-pages", &lost, &f, true).await;
    let last = out.lines().last().unwrap();
    assert!(last.starts_with("nothing was done"), "{out}");
}
