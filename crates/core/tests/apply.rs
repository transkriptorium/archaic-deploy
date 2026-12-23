mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_core::*;
use support::{FakeHost, FakeProbe};

const D: &str = "sha256:d825baf9ce4b1b6bfc5ecc7b79880c7e6748c65a72d697ce3d47607aafa84c6e";
const F: &str = "f";

fn placed() -> Placed {
    let f = FleetFile::from_yaml(
        "fleet: f\nlive_recipes: [r0]\nhosts:\n  gpu1:\n    kind: agent\n    url: \"http://10.0.0.5:7070\"\n    key_env: K\n    gpus: [{index: 0, total_mib: 1000}]\n    bind: 10.0.0.5\n    ports: {from: 8300, to: 8305}\n    mount_roots: [/models]\n",
    )
    .unwrap();
    let c = Catalogue::from_yaml(&format!(
        "vllm:\n  org/a:\n    image: \"reg.test/vllm@{D}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: 0.5}}]\n"
    ))
    .unwrap();
    let r =
        RecipeReqs::from_json(r#"{"recipe":"r0","models":{"vllm":{"model":"org/a"}}}"#).unwrap();
    place(&derive(&[r], &c, &f).unwrap(), &f, &[]).unwrap()
}

fn live_of(p: &Placed) -> Vec<Live> {
    p.deployments
        .iter()
        .map(|d| Live {
            name: String::new(),
            host: d.placement.host.clone(),
            id: ContainerId(format!("c-{}", d.name)),
            deployment: d.name.clone(),
            state: ContainerState::Running,
            spec_hash: Some("stale".into()),
            fleet: Some(F.into()),
            image: d.image.to_string(),
            port: Some(d.placement.port.into_inner()),
        })
        .collect()
}

struct Rig {
    host: Arc<FakeHost>,
    probe: Arc<FakeProbe>,
    hosts: BTreeMap<HostName, Arc<dyn Host>>,
    file: DeploymentsFile,
    p: Placed,
}

fn rig() -> Rig {
    let p = placed();
    let host = Arc::new(FakeHost::new());
    host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 1000,
        free_mib: 1000,
        holders: vec![],
    }]);
    let probe = Arc::new(FakeProbe::new());
    probe.set(
        "http://10.0.0.5:8300",
        Observed {
            health: Some(HealthReport {
                ok: true,
                model: None,
            }),
            models: Some(vec![ModelEntry {
                id: "org/a".into(),
                max_model_len: Some(4096),
            }]),
        },
    );
    let file = DeploymentsFile {
        fleet: Some(F.into()),
        hosts: FleetFile::from_yaml(
            "fleet: f\nlive_recipes: [r0]\nhosts:\n  gpu1:\n    kind: agent\n    url: \"http://10.0.0.5:7070\"\n    key_env: K\n    gpus: [{index: 0, total_mib: 1000}]\n    bind: 10.0.0.5\n    ports: {from: 8300, to: 8305}\n    mount_roots: [/models]\n",
        )
        .unwrap()
        .hosts_map(),
        deployments: p.deployments.clone(),
    };
    let hosts: BTreeMap<HostName, Arc<dyn Host>> = [(
        p.deployments[0].placement.host.clone(),
        host.clone() as Arc<dyn Host>,
    )]
    .into();
    Rig {
        host,
        probe,
        hosts,
        file,
        p,
    }
}

fn opts() -> ApplyOpts {
    ApplyOpts {
        allow_moves: false,
        force_leases: false,
        proceed_without: Default::default(),
        wait: Duration::from_secs(5),
        poll: Duration::from_millis(1),
    }
}

async fn run(
    r: &Rig,
    live: &[Live],
    leases: BTreeMap<DeploymentName, u32>,
    late: BTreeMap<DeploymentName, u32>,
) -> (Result<ApplySummary, String>, Vec<StepOutcome>) {
    let plan = make_plan(F, &r.p, live, Some(&leases), &BTreeMap::new()).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let res = apply_items(
        &plan,
        &r.file,
        live,
        &r.hosts,
        r.probe.clone(),
        &opts(),
        &move || {
            let l = late.clone();
            Box::pin(async move { Ok(l) })
        },
        &tx,
    )
    .await;
    drop(tx);
    let mut steps = vec![];
    while let Some(s) = rx.recv().await {
        // Progress lines depend on how many polls the wait took.
        if !matches!(s.outcome, StepOutcome::Progress { .. }) {
            steps.push(s.outcome);
        }
    }
    (res, steps)
}

#[tokio::test]
async fn apply_items_stops_before_same_host_update_and_reports_each_step() {
    let r = rig();
    let live = live_of(&r.p);
    let name = r.p.deployments[0].name.clone();
    r.host
        .add_container(&format!("c-{name}"), name.as_ref(), ContainerState::Running);
    let (res, steps) = run(&r, &live, BTreeMap::new(), BTreeMap::new()).await;
    assert!(res.unwrap().ready);
    assert_eq!(
        r.host.calls(),
        vec![
            format!("stop c-{name}"),
            format!("start archaic-deploy-{name}")
        ]
    );
    assert_eq!(
        steps,
        vec![
            StepOutcome::Stopped,
            StepOutcome::Started,
            StepOutcome::Ready
        ]
    );
}

#[tokio::test]
async fn apply_items_refuses_foreign_collision_and_changes_nothing() {
    let r = rig();
    let mut foreign = live_of(&r.p).remove(0);
    foreign.deployment = DeploymentName::try_new("theirs").unwrap();
    foreign.id = ContainerId("c-theirs".into());
    foreign.fleet = None;
    let (res, steps) = run(&r, &[foreign], BTreeMap::new(), BTreeMap::new()).await;
    assert!(res.err().unwrap().starts_with("refused:"));
    assert!(r.host.calls().is_empty() && steps.is_empty());
}

#[tokio::test]
async fn late_lease_check_skips_a_stop_that_gained_a_lease() {
    let r = rig();
    let mut old = live_of(&r.p).remove(0);
    let gone = DeploymentName::try_new("old-0").unwrap();
    old.deployment = gone.clone();
    old.id = ContainerId("c-old-0".into());
    let late = [(gone.clone(), 1)].into();
    let (res, steps) = run(&r, &[old], [(gone, 0)].into(), late).await;
    assert!(res.unwrap().skipped);
    assert!(steps.contains(&StepOutcome::Skipped(Skip::LateLeases { n: 1 })));
    assert!(!r.host.calls().iter().any(|c| c.starts_with("stop")));
}

#[test]
fn check_fresh_names_which_hash_changed() {
    let r = rig();
    let a = make_plan(F, &r.p, &[], Some(&BTreeMap::new()), &BTreeMap::new()).unwrap();
    let mut b = a.clone();
    assert!(check_fresh(&a, &b).is_ok());
    b.live_hash = "x".into();
    assert_eq!(
        check_fresh(&a, &b).unwrap_err(),
        "plan is stale: live state changed"
    );
}

/// A move arrives on this machine: its source stops elsewhere, by somebody else, so nothing here waits for what is kept.
#[tokio::test]
async fn a_start_does_not_wait_for_what_is_kept_when_it_stops_nothing() {
    let r = rig();
    let d = r.p.deployments[0].clone();
    let mut other = d.clone();
    other.name = DeploymentName::try_new("dead-0").unwrap();
    other.placement.port = Port::try_new(8301).unwrap();
    let mut file = r.file.clone();
    file.deployments.push(other);
    let mut from = d.placement.clone();
    from.host = HostName::try_new("elsewhere").unwrap();
    let plan = Plan {
        fleet: F.into(),
        items: vec![PlanItem {
            name: d.name.clone(),
            action: Action::Move,
            host: d.placement.host.clone(),
            from: Some(from),
            to: Some(d.placement.clone()),
            container: None,
            leases: Some(0),
            reason: String::new(),
        }],
        budgets: vec![],
        foreign: vec![],
        warnings: vec![],
        derived_hash: String::new(),
        live_hash: String::new(),
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let o = ApplyOpts {
        allow_moves: true,
        wait: Duration::from_secs(1),
        ..opts()
    };
    let none = || -> BoxFuture<'static, Result<BTreeMap<DeploymentName, u32>, String>> {
        Box::pin(async { Ok(BTreeMap::new()) })
    };
    let s = apply_items(&plan, &file, &[], &r.hosts, r.probe.clone(), &o, &none, &tx).await;
    assert!(s.unwrap().ready);
}
