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
        stop_first: Default::default(),
        looked_after: Default::default(),
        wait: Duration::from_secs(5),
        poll: Duration::from_millis(1),
        handover: None,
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
    // what goes beside the old one has tests of its own
    let o = ApplyOpts {
        stop_first: r.file.deployments.iter().map(|d| d.name.clone()).collect(),
        ..opts()
    };
    let res = apply_items(
        &plan,
        &r.file,
        live,
        &r.hosts,
        r.probe.clone(),
        &o,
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
        refused: vec![],
        waiting: vec![],
        without_entry: vec![],
        items: vec![PlanItem {
            name: d.name.clone(),
            action: Action::Move,
            host: d.placement.host.clone(),
            from: Some(from),
            to: Some(d.placement.clone()),
            container: None,
            leases: Some(0),
            reason: String::new(),
            interrupts: None,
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

/// Two moves and a deletion. Both new containers got ready, and one dies before its source is stopped. Or: a move and a deletion,
/// and another service that is kept and does not answer. Each time the living move's source goes, and nothing else.
#[tokio::test]
async fn of_two_moves_only_the_one_whose_target_still_lives_stops_its_source() {
    for (on_demand, kept) in [(false, false), (true, false), (false, true)] {
        let mut r = rig();
        let a = r.p.deployments[0].clone();
        let mut b = a.clone();
        b.name = DeploymentName::try_new("b-0").unwrap();
        b.placement.port = Port::try_new(8301).unwrap();
        if on_demand {
            b.policy.kind = PolicyKind::OnDemand;
        }
        if kept {
            r.host.run_outside("c-b-0", &b);
            r.host.set_container_label("c-b-0", LABEL_FLEET, F);
        } else {
            let well = r.probe.probe(&a.placement.url(), a.service.clone()).await;
            r.probe.set("http://10.0.0.5:8301", well);
        }
        // each half of the card
        r.file.deployments = vec![a.clone(), b.clone()];
        let source = Arc::new(FakeHost::new());
        let elsewhere = HostName::try_new("gpu2").unwrap();
        r.hosts.insert(elsewhere.clone(), source.clone());
        let mut live = Vec::new();
        let mut items = Vec::new();
        for d in [&a, &b].into_iter().take(if kept { 1 } else { 2 }) {
            source.run_outside(&format!("src-{}", d.name), d);
            let mut from = d.placement.clone();
            from.host = elsewhere.clone();
            let id = ContainerId(format!("src-{}", d.name));
            live.push(Live {
                id: id.clone(),
                host: elsewhere.clone(),
                deployment: d.name.clone(),
                ..live_of(&r.p).remove(0)
            });
            items.push(PlanItem {
                name: d.name.clone(),
                action: Action::Move,
                host: d.placement.host.clone(),
                from: Some(from),
                to: Some(d.placement.clone()),
                container: Some(id),
                leases: Some(0),
                reason: String::new(),
                interrupts: None,
            });
        }
        let old = DeploymentName::try_new("old-0").unwrap();
        live.push(Live {
            id: ContainerId("c-old".into()),
            deployment: old.clone(),
            ..live_of(&r.p).remove(0)
        });
        items.push(PlanItem {
            name: old,
            action: Action::Delete,
            host: a.placement.host.clone(),
            from: None,
            to: None,
            container: Some(ContainerId("c-old".into())),
            leases: Some(0),
            reason: String::new(),
            interrupts: None,
        });
        let plan = Plan {
            fleet: F.into(),
            refused: vec![],
            waiting: vec![],
            without_entry: vec![],
            items,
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
        // asked for after every start was ready and before anything is stopped
        let target = r.host.clone();
        let dies = move || -> BoxFuture<'static, Result<BTreeMap<DeploymentName, u32>, String>> {
            if !kept {
                target.set_container_state("c-b-0", ContainerState::Exited { code: 1 });
            }
            Box::pin(async { Ok(BTreeMap::new()) })
        };
        let res = apply_items(
            &plan,
            &r.file,
            &live,
            &r.hosts,
            r.probe.clone(),
            &o,
            &dies,
            &tx,
        )
        .await;
        let e = res.err().expect("not a success");
        let why = match kept {
            true => "b-0 (starting)",
            false => "b-0 (its container exited with code 1)",
        };
        assert!(e.contains(why), "{e}");
        assert_eq!(
            source.calls(),
            [format!("stop src-{}", a.name)],
            "{on_demand}: {e}"
        );
        assert!(
            !r.host.calls().iter().any(|c| c.starts_with("stop")),
            "{:?}",
            r.host.calls()
        );
    }
}

/// An on-demand service that crashed some time ago lies there until somebody needs it. No apply starts one under a new name, so it
/// can take over from what is deleted only when that has its own name.
#[tokio::test]
async fn a_dead_on_demand_service_holds_up_only_what_has_its_name() {
    let r = rig();
    let always = r.p.deployments[0].clone();
    let mut lazy = always.clone();
    lazy.name = DeploymentName::try_new("lazy-0").unwrap();
    lazy.placement.port = Port::try_new(8301).unwrap();
    lazy.policy.kind = PolicyKind::OnDemand;
    let file = DeploymentsFile {
        deployments: vec![always.clone(), lazy.clone()],
        ..r.file.clone()
    };
    for (gone, stops) in [("old-0", true), ("lazy-0", false)] {
        r.host.run_outside("c-always", &always);
        r.host.run_outside("c-lazy", &lazy);
        for id in ["c-always", "c-lazy"] {
            r.host.set_container_label(id, LABEL_FLEET, F);
        }
        r.host
            .set_container_state("c-lazy", ContainerState::Exited { code: 1 });
        let mut live = live_of(&r.p).remove(0);
        live.deployment = DeploymentName::try_new(gone).unwrap();
        live.id = ContainerId("c-gone".into());
        let plan = Plan {
            fleet: F.into(),
            refused: vec![],
            waiting: vec![],
            without_entry: vec![],
            items: vec![PlanItem {
                name: live.deployment.clone(),
                action: Action::Delete,
                host: live.host.clone(),
                from: None,
                to: None,
                container: Some(live.id.clone()),
                leases: Some(0),
                reason: String::new(),
                interrupts: None,
            }],
            budgets: vec![],
            foreign: vec![],
            warnings: vec![],
            derived_hash: String::new(),
            live_hash: String::new(),
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let o = ApplyOpts {
            wait: Duration::from_secs(1),
            ..opts()
        };
        let none = || -> BoxFuture<'static, Result<BTreeMap<DeploymentName, u32>, String>> {
            Box::pin(async { Ok(BTreeMap::new()) })
        };
        let before = r.host.calls().len();
        let res = apply_items(
            &plan,
            &file,
            &[live],
            &r.hosts,
            r.probe.clone(),
            &o,
            &none,
            &tx,
        )
        .await;
        assert_eq!(res.is_ok(), stops, "{gone}: {:?}", res.err());
        let calls = r.host.calls()[before..].to_vec();
        assert_eq!(
            calls.contains(&"stop c-gone".into()),
            stops,
            "{gone}: {calls:?}"
        );
    }
}

/// One answer that does not come is no reason to leave a source running: the next plan would take it for a deletion.
#[tokio::test(start_paused = true)]
async fn a_moves_target_is_asked_more_than_once() {
    let mut r = rig();
    let d = r.p.deployments[0].clone();
    let source = Arc::new(FakeHost::new());
    source.run_outside("src", &d);
    let elsewhere = HostName::try_new("gpu2").unwrap();
    r.hosts.insert(elsewhere.clone(), source.clone());
    let mut live = live_of(&r.p).remove(0);
    live.host = elsewhere.clone();
    live.id = ContainerId("src".into());
    let mut from = d.placement.clone();
    from.host = elsewhere;
    let plan = Plan {
        fleet: F.into(),
        refused: vec![],
        waiting: vec![],
        without_entry: vec![],
        items: vec![PlanItem {
            name: d.name.clone(),
            action: Action::Move,
            host: d.placement.host.clone(),
            from: Some(from),
            to: Some(d.placement.clone()),
            container: Some(live.id.clone()),
            leases: Some(0),
            reason: String::new(),
            interrupts: None,
        }],
        budgets: vec![],
        foreign: vec![],
        warnings: vec![],
        derived_hash: String::new(),
        live_hash: String::new(),
    };
    let o = ApplyOpts {
        allow_moves: true,
        poll: Duration::from_millis(50),
        ..opts()
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    // after it was ready it is slow for a moment
    let (probe, url) = (r.probe.clone(), d.placement.url().to_string());
    let well = r.probe.probe(&d.placement.url(), d.service).await;
    let slow = move || -> BoxFuture<'static, Result<BTreeMap<DeploymentName, u32>, String>> {
        probe.set(&url, Observed::default());
        let (probe, url, well) = (probe.clone(), url.clone(), well.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(70)).await;
            probe.set(&url, well);
        });
        Box::pin(async { Ok(BTreeMap::new()) })
    };
    let live = [live];
    let res = apply_items(
        &plan,
        &r.file,
        &live,
        &r.hosts,
        r.probe.clone(),
        &o,
        &slow,
        &tx,
    )
    .await;
    assert!(res.is_ok(), "{:?}", res.err());
    assert_eq!(source.calls(), ["stop src"]);
}

/// Another apply that replaces a container removes it first and makes the new one: for a moment it does not run.
#[tokio::test(start_paused = true)]
async fn a_container_that_is_being_replaced_is_not_given_up() {
    let r = rig();
    let d = r.p.deployments[0].clone();
    r.host.run_outside("c", &d);
    r.host.set_container_label("c", LABEL_FLEET, F);
    r.host
        .set_container_state("c", ContainerState::Exited { code: -1 });
    let h = r.host.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        h.set_container_state("c", ContainerState::Running);
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let one = |n: &DeploymentName| *n != d.name;
    let lost = |_: &DeploymentName| Some("and nobody starts it again");
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    let poll = Duration::from_millis(60);
    let none = Default::default();
    let ask = &*r.probe;
    let w = wait_standing(&r.file, &one, &none, &lost, &r.hosts, ask, poll, until, &tx).await;
    assert_eq!(w, Ok(()));
}
