use std::collections::BTreeMap;

use archaic_deploy_core::*;

const D: &str = "sha256:d825baf9ce4b1b6bfc5ecc7b79880c7e6748c65a72d697ce3d47607aafa84c6e";
const F: &str = "f";

fn placed(image: &str, port_from: u16, tier: &str) -> Placed {
    let f = FleetFile::from_yaml(&format!(
        "fleet: f\nlive_recipes: [r0]\nhosts:\n  gpu1:\n    kind: agent\n    url: \"http://10.0.0.5:7070\"\n    key_env: K\n    gpus: [{{index: 0, total_mib: 1000}}]\n    bind: 10.0.0.5\n    ports: {{from: {port_from}, to: {}}}\n    mount_roots: [/models]\n",
        port_from + 5
    ))
    .unwrap();
    let c = Catalogue::from_yaml(&format!(
        "vllm:\n  org/a:\n    image: \"{image}@{D}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: {tier}}}]\n"
    ))
    .unwrap();
    let r =
        RecipeReqs::from_json(r#"{"recipe":"r0","models":{"vllm":{"model":"org/a"}}}"#).unwrap();
    place(&derive(&[r], &c, &f).unwrap(), &f, &[]).unwrap()
}

fn live_of(p: &Placed, fleet: Option<&str>) -> Vec<Live> {
    p.deployments
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let s = container_spec(d, fleet).unwrap();
            Live {
                name: String::new(),
                host: d.placement.host.clone(),
                id: ContainerId(format!("c{i}")),
                deployment: d.name.clone(),
                state: ContainerState::Running,
                spec_hash: Some(spec_hash(&s).unwrap()),
                fleet: fleet.map(String::from),
                image: d.image.to_string(),
                port: Some(d.placement.port.into_inner()),
            }
        })
        .collect()
}

fn plan(p: &Placed, live: &[Live]) -> Plan {
    make_plan(F, p, live, Some(&BTreeMap::new()), &BTreeMap::new()).unwrap()
}

fn actions(p: &Plan) -> Vec<Action> {
    p.items.iter().map(|i| i.action).collect()
}

#[test]
fn applied_state_is_all_keep_and_has_no_changes() {
    let p = placed("v/v:1", 8300, "0.5");
    let pl = plan(&p, &live_of(&p, Some(F)));
    assert_eq!(actions(&pl), [Action::Keep]);
    assert!(!pl.has_changes() && pl.foreign.is_empty() && pl.warnings.is_empty());
    assert_eq!(pl.items[0].leases, Some(0));
    assert_eq!(
        pl.derived_hash,
        plan(&p, &live_of(&p, Some(F))).derived_hash
    );
}

#[test]
fn nothing_live_is_create() {
    let p = placed("v/v:1", 8300, "0.5");
    let pl = plan(&p, &[]);
    assert_eq!(actions(&pl), [Action::Create]);
    assert!(pl.has_changes());
}

#[test]
fn image_change_is_update() {
    let old = placed("v/v:1", 8300, "0.5");
    let new = placed("v/v:2", 8300, "0.5");
    assert_eq!(
        actions(&plan(&new, &live_of(&old, Some(F)))),
        [Action::Update]
    );
}

#[test]
fn port_change_is_move() {
    let old = placed("v/v:1", 8300, "0.5");
    let new = placed("v/v:1", 8400, "0.5");
    let pl = plan(&new, &live_of(&old, Some(F)));
    assert_eq!(actions(&pl), [Action::Move]);
    assert_eq!(pl.items[0].from.as_ref().unwrap().port.into_inner(), 8300);
}

#[test]
fn unlabelled_container_same_name_is_adopt() {
    let p = placed("v/v:1", 8300, "0.5");
    let mut l = live_of(&p, None);
    l[0].spec_hash = None;
    l[0].port = None;
    l[0].image = "other".into();
    let pl = plan(&p, &l);
    assert_eq!(actions(&pl), [Action::Adopt]);
    assert!(pl.foreign.is_empty());
}

#[test]
fn unlabelled_container_same_host_port_image_is_adopt() {
    let p = placed("v/v:1", 8300, "0.5");
    let mut l = live_of(&p, None);
    l[0].spec_hash = None;
    l[0].deployment = DeploymentName::try_new("legacy").unwrap();
    let pl = plan(&p, &l);
    assert_eq!(actions(&pl), [Action::Adopt]);
    assert!(pl.foreign.is_empty());
}

#[test]
fn unlabelled_container_matching_nothing_is_foreign() {
    let p = placed("v/v:1", 8300, "0.5");
    let mut l = live_of(&p, None);
    l[0].deployment = DeploymentName::try_new("legacy").unwrap();
    l[0].port = Some(9999);
    let pl = plan(&p, &l);
    assert_eq!(actions(&pl), [Action::Create]);
    assert_eq!(pl.foreign.len(), 1);
}

#[test]
fn other_fleet_container_is_foreign_never_delete() {
    let p = placed("v/v:1", 8300, "0.5");
    let mut l = live_of(&p, Some("other"));
    // same name as the derived deployment, and another that nothing wants
    let mut extra = l[0].clone();
    extra.deployment = DeploymentName::try_new("stray").unwrap();
    l.push(extra);
    let pl = plan(&p, &l);
    assert_eq!(actions(&pl), [Action::Create]);
    assert_eq!(pl.foreign.len(), 2);
    assert!(pl.items.iter().all(|i| i.action != Action::Delete));
}

#[test]
fn running_but_no_longer_required_is_delete() {
    let p = placed("v/v:1", 8300, "0.5");
    let mut l = live_of(&p, Some(F));
    let mut gone = l[0].clone();
    gone.deployment = DeploymentName::try_new("gone-0").unwrap();
    l.push(gone);
    let pl = plan(&p, &l);
    let del: Vec<_> = pl
        .items
        .iter()
        .filter(|i| i.action == Action::Delete)
        .collect();
    assert_eq!(del.len(), 1);
    assert_eq!(del[0].name.as_ref() as &str, "gone-0");
    assert!(pl.foreign.is_empty());
}

#[test]
fn no_server_warns_leases_unchecked() {
    let p = placed("v/v:1", 8300, "0.5");
    let pl = make_plan(F, &p, &live_of(&p, Some(F)), None, &BTreeMap::new()).unwrap();
    assert_eq!(pl.warnings, ["leases cannot be checked (no --server)"]);
}

#[test]
fn lease_held_item_is_flagged() {
    let p = placed("v/v:1", 8300, "0.5");
    let name = p.deployments[0].name.clone();
    let m = BTreeMap::from([(name.clone(), 2)]);
    let pl = make_plan(F, &p, &live_of(&p, Some(F)), Some(&m), &BTreeMap::new()).unwrap();
    assert_eq!(pl.items[0].leases, Some(2));
    assert!(
        pl.warnings
            .iter()
            .any(|w| w.contains(name.as_ref() as &str))
    );
}

#[test]
fn budget_before_and_after_per_card() {
    let p = placed("v/v:1", 8300, "0.5");
    let fresh = plan(&p, &[]);
    assert_eq!(
        (fresh.budgets[0].before_mib, fresh.budgets[0].after_mib),
        (0, 500)
    );
    let kept = plan(&p, &live_of(&p, Some(F)));
    assert_eq!(
        (kept.budgets[0].before_mib, kept.budgets[0].after_mib),
        (500, 500)
    );
}

#[test]
fn foreign_nvml_use_only_warns() {
    let p = placed("v/v:1", 8300, "0.5");
    let n = BTreeMap::from([((HostName::try_new("gpu1").unwrap(), 0), 800)]);
    let pl = make_plan(F, &p, &[], Some(&BTreeMap::new()), &n).unwrap();
    assert_eq!(pl.warnings.len(), 1);
    assert_eq!(pl.budgets[0].after_mib, 500);
}

#[test]
fn plan_round_trips_json() {
    let p = placed("v/v:1", 8300, "0.5");
    let mut l = live_of(&p, Some("other"));
    l.extend(live_of(&p, Some(F)));
    let pl = plan(&p, &l);
    let back: Plan = serde_json::from_str(&serde_json::to_string(&pl).unwrap()).unwrap();
    assert_eq!(back, pl);
}

#[test]
fn create_conflicting_with_a_foreign_container_warns_and_touches_nothing() {
    let p = placed("v/v:1", 8300, "0.5");
    let by_name = live_of(&p, Some("other"));
    let pl = plan(&p, &by_name);
    assert_eq!(actions(&pl), [Action::Create]);
    assert!(pl.warnings.iter().any(|w| w.contains("conflicts with foreign container c0") && w.contains("fleet other")));
    let mut by_port = live_of(&p, None);
    by_port[0].deployment = DeploymentName::try_new("legacy").unwrap();
    by_port[0].port = Some(8300);
    let pl = plan(&p, &by_port);
    assert!(pl.warnings.iter().any(|w| w.contains("not archaic-deploy")));
    assert_eq!(pl.foreign.len(), 1);
}

#[test]
fn unlabelled_container_with_a_spec_hash_is_not_adopted() {
    let p = placed("v/v:1", 8300, "0.5");
    let pl = plan(&p, &live_of(&p, None));
    assert_eq!(actions(&pl), [Action::Create]);
    assert_eq!(pl.foreign.len(), 1);
}

#[test]
fn unknown_live_port_warns() {
    let p = placed("v/v:1", 8300, "0.5");
    let mut l = live_of(&p, Some(F));
    l[0].port = None;
    let pl = plan(&p, &l);
    assert_eq!(actions(&pl), [Action::Keep]);
    assert!(
        pl.warnings
            .iter()
            .any(|w| w.contains("moves cannot be detected"))
    );
}

#[test]
fn gpu_change_is_update() {
    let old = placed("v/v:1", 8300, "0.5");
    let mut new = old.clone();
    new.deployments[0].placement.gpu = 1;
    assert_eq!(
        actions(&plan(&new, &live_of(&old, Some(F)))),
        [Action::Update]
    );
}

/// A plan compares what is wanted. One that dies and comes back must not turn a plan somebody has read into a stale one.
#[test]
fn whether_a_container_runs_changes_no_plan() {
    let p = placed("v/v:1", 8300, "0.5");
    let mut live = live_of(&p, Some(F));
    let before = plan(&p, &live);
    live[0].state = ContainerState::Exited { code: 128 };
    let now = plan(&p, &live);
    assert_eq!(actions(&now), [Action::Keep]);
    let said = &now.warnings[..];
    assert!(
        matches!(said, [w] if w.contains("does not run")),
        "{said:?}"
    );
    check_fresh(&before, &now).unwrap();
}

/// `what` on the card, and a container of it with another content, on a port of its own.
fn changed(tier: &str) -> (Placed, Vec<Live>) {
    let p = placed("v/v:1", 8300, tier);
    let mut live = live_of(&p, Some(F));
    live[0].spec_hash = Some("of another content".into());
    live[0].port = Some(8301);
    (p, live)
}

#[test]
fn a_change_runs_beside_the_old_one_when_the_card_has_room() {
    let (p, live) = changed("0.4");
    let pl = plan(&p, &live);
    assert_eq!(actions(&pl), [Action::Update]);
    assert!(pl.items[0].beside() && pl.items[0].interrupts.is_none());
    // what others use on the card counts: 1000 in all, 400 twice, 300 of others
    let others = BTreeMap::from([((HostName::try_new("gpu1").unwrap(), 0), 300)]);
    let pl = make_plan(F, &p, &live, None, &others).unwrap();
    assert_eq!(
        pl.items[0].interrupts,
        Some(Interrupts::NoRoom { missing_mib: 102 })
    );
    assert!(!pl.items[0].beside());
    // and of one that does not run there is only one
    let (p, mut live) = changed("0.9");
    assert!(plan(&p, &live).items[0].interrupts.is_some());
    live[0].state = ContainerState::Exited { code: 1 };
    assert_eq!(plan(&p, &live).items[0].interrupts, None);
}

#[test]
fn a_plan_says_why_two_cannot_run_side_by_side() {
    let (p, mut live) = changed("0.4");
    live[0].port = Some(8300);
    let pl = plan(&p, &live);
    assert_eq!(pl.items[0].interrupts, Some(Interrupts::SamePort));
    let (mut p, live) = changed("0.4");
    let Settings::Vllm(s) = &mut p.deployments[0].settings else {
        panic!()
    };
    s.mounts = vec![Mount {
        host_path: "/models/own".into(),
        container_path: "/own".into(),
        read_only: false,
        scratch: false,
    }];
    let pl = plan(&p, &live);
    assert_eq!(pl.items[0].interrupts, Some(Interrupts::SharedFolder));
    // each has a folder of its own
    let mut own = p.clone();
    let Settings::Vllm(s) = &mut own.deployments[0].settings else {
        panic!()
    };
    s.mounts[0].scratch = true;
    assert_eq!(plan(&own, &live).items[0].interrupts, None);
    // the plan of a control that does not know of it yet is read as before
    let mut v = serde_json::to_value(&pl.items[0]).unwrap();
    v.as_object_mut().unwrap().remove("interrupts");
    let old: PlanItem = serde_json::from_value(v).unwrap();
    assert_eq!(old.interrupts, None);
}

/// Both run: an apply gave up while the new one was loading.
#[test]
fn of_two_containers_the_one_with_the_content_stays() {
    let (p, mut live) = changed("0.4");
    let mut new = live_of(&p, Some(F)).remove(0);
    new.id = ContainerId("new".into());
    live.push(new);
    let pl = plan(&p, &live);
    let of = |a: Action| pl.items.iter().find(|i| i.action == a).unwrap();
    assert_eq!(of(Action::Keep).container, Some(ContainerId("new".into())));
    assert_eq!(of(Action::Delete).container, Some(live[0].id.clone()));
    assert!(of(Action::Delete).reason.contains("replaced"));
}

/// Each that goes beside is there twice at the same time.
#[test]
fn two_changes_on_one_card_share_its_room() {
    let mut p = placed("v/v:1", 8300, "0.3");
    let mut second = p.deployments[0].clone();
    second.name = DeploymentName::try_new("vllm-org-a-1").unwrap();
    second.placement.port = Port::try_new(8302).unwrap();
    p.deployments.push(second);
    p.budgets[0].always_on_mib *= 2;
    let mut live = live_of(&p, Some(F));
    for (n, l) in live.iter_mut().enumerate() {
        l.spec_hash = Some("of another content".into());
        l.port = Some(8303 + n as u16);
    }
    // 1000 in all: two of 300, and room for one more
    let pl = plan(&p, &live);
    assert_eq!(pl.items[0].interrupts, None);
    assert!(matches!(
        pl.items[1].interrupts,
        Some(Interrupts::NoRoom { .. })
    ));
}

/// A container of a version before the digits, under the plain name, and beside it the one that brought it back.
#[test]
fn of_two_alike_the_one_that_runs_stays() {
    let p = placed("v/v:1", 8300, "0.4");
    let good = live_of(&p, Some(F)).remove(0);
    let mut dead = good.clone();
    dead.id = ContainerId("dead".into());
    dead.state = ContainerState::Exited { code: 137 };
    for live in [[good.clone(), dead.clone()], [dead, good]] {
        let pl = plan(&p, &live);
        assert_eq!(actions(&pl), [Action::Keep, Action::Delete]);
        assert_eq!(pl.items[1].container.as_ref().unwrap().0, "dead");
        assert!(pl.warnings.is_empty(), "{:?}", pl.warnings);
    }
}

#[test]
fn a_plan_says_what_an_old_node_and_the_operator_do() {
    let (p, live) = changed("0.4");
    let name = p.deployments[0].name.clone();
    let of = |h: &str| std::collections::BTreeSet::from([HostName::try_new(h).unwrap()]);
    let mut pl = plan(&p, &live);
    pl.on_old_nodes(&of("gpu2"));
    assert!(pl.items[0].beside(), "that is another machine");
    pl.on_old_nodes(&of("gpu1"));
    assert_eq!(pl.items[0].interrupts, Some(Interrupts::OldNode));
    assert!(!pl.items[0].beside());
    let mut pl = plan(&p, &live);
    assert!(pl.stop_first(&name));
    assert_eq!(pl.items[0].interrupts, Some(Interrupts::Asked));
    // a reason that is there stays
    let (p, mut live) = changed("0.4");
    live[0].port = Some(8300);
    let mut pl = plan(&p, &live);
    pl.on_old_nodes(&of("gpu1"));
    assert!(pl.stop_first(&name));
    assert_eq!(pl.items[0].interrupts, Some(Interrupts::SamePort));
    // nothing is replaced
    let mut pl = plan(&p, &live_of(&p, Some(F)));
    assert!(!pl.stop_first(&name));
}

#[test]
fn what_a_refused_recipe_needs_is_not_taken_for_unneeded() {
    let p = placed("v/v:1", 8300, "0.4");
    let mut live = live_of(&p, Some(F));
    let mut more = |name: &str, id: &str| {
        let mut l = live[0].clone();
        l.id = ContainerId(id.into());
        l.deployment = DeploymentName::try_new(name).unwrap();
        l.port = Some(8350);
        live.push(l);
    };
    more("layout-0", "c-layout");
    more("other-0", "c-other");
    let own = p.deployments[0].name.to_string();
    more(&own, "c-before");
    let refused = || Refused {
        recipe: "lost".into(),
        why: "no".into(),
        models: vec![ModelId::try_new("org/a").unwrap()],
        services: vec!["layout".into()],
        service_models: vec![],
        left_alone: vec![],
    };
    let mut pl = plan(&p, &live);
    pl.refuse(vec![refused()], &p, &live, &BTreeMap::new());
    let of: Vec<_> = pl
        .items
        .iter()
        .map(|i| (i.name.to_string(), i.action))
        .collect();
    // what another recipe needs too is planned as ever, and so is an old container of it
    let want = [
        ("other-0".to_owned(), Action::Delete),
        (own.clone(), Action::Keep),
        (own, Action::Delete),
    ];
    assert_eq!(of, want);
    // whoever reads the plan sees why it still runs
    for i in pl.items.iter().filter(|i| i.action == Action::Delete) {
        assert!(
            i.reason
                .ends_with("stays as long as a recipe is refused (lost)"),
            "{i:?}"
        );
    }
    let left: Vec<_> = pl.refused[0]
        .left_alone
        .iter()
        .map(|n| n.to_string())
        .collect();
    assert_eq!(left, ["layout-0", "vllm-org-a-0"]);
    // it stands before everything else, and a plan without it is written as before
    let v = serde_json::to_string(&pl).unwrap();
    assert!(v.find("refused").unwrap() < v.find("items").unwrap());
    assert!(
        !serde_json::to_string(&plan(&p, &live))
            .unwrap()
            .contains("refused")
    );
    assert!(check_fresh(&pl, &plan(&p, &live)).is_err());
}

/// What would be deleted stays, so its place is not free: whoever needs it is not even tried.
#[test]
fn a_new_one_waits_for_the_place_of_what_stays_for_a_refused_recipe() {
    let refused = || {
        vec![Refused {
            recipe: "lost".into(),
            why: "no".into(),
            models: vec![],
            services: vec!["layout".into()],
            service_models: vec![],
            left_alone: vec![],
        }]
    };
    // a card of 1000 MiB; the new one needs 401, rounded up
    let p = placed("v/v:1", 8300, "0.4");
    let mut old = live_of(&p, Some(F)).remove(0);
    old.port = Some(8301);
    let gpu1 = (HostName::try_new("gpu1").unwrap(), 0);
    let ask = |name: &str, port: u16, used: u64, refused: Vec<Refused>| {
        let mut l = old.clone();
        l.deployment = DeploymentName::try_new(name).unwrap();
        l.port = Some(port);
        let outside = BTreeMap::from([(gpu1.clone(), used)]);
        let mut pl = make_plan(F, &p, std::slice::from_ref(&l), None, &outside).unwrap();
        pl.refuse(refused, &p, &[l], &outside);
        pl
    };
    let starts = |pl: &Plan| pl.items.iter().any(|i| i.action == Action::Create);
    // the one that would go, and the one that the refused recipe needs
    for name in ["stray-0", "layout-0"] {
        let pl = ask(name, 8301, 700, refused());
        assert!(!starts(&pl), "{name}");
        let [w] = &pl.waiting[..] else {
            panic!("{name}: {:?}", pl.waiting)
        };
        assert_eq!(w.name, p.deployments[0].name);
        let why = format!(
            "needs 401 MiB on gpu1 gpu0, where 300 MiB are free while {name} stays because of a refused recipe (lost)"
        );
        assert_eq!(w.why, why);
        // just enough
        let pl = ask(name, 8301, 599, refused());
        assert!(
            starts(&pl) && pl.waiting.is_empty(),
            "{name}: {:?}",
            pl.waiting
        );
        // its port
        let port = p.deployments[0].placement.port.into_inner();
        let pl = ask(name, port, 0, refused());
        let why = &pl.waiting[0].why;
        let port = format!("needs port {port} of gpu1, which {name} has");
        assert!(!starts(&pl) && why.contains(&port), "{why}");
    }
    // without a refused recipe it is as ever: tried, as the other one goes afterwards
    let pl = ask("stray-0", 8301, 700, vec![]);
    assert!(starts(&pl) && pl.waiting.is_empty());
}

/// Another recipe wants the same service otherwise. It runs for the refused one too, so it is not touched: the change waits, and so
/// does whoever needs the place that it would leave.
#[test]
fn a_change_of_what_a_refused_recipe_needs_waits() {
    let p = placed("v/v:2", 8300, "0.4");
    let old = placed("v/v:1", 8300, "0.4");
    let name = p.deployments[0].name.clone();
    let refused = || {
        vec![Refused {
            recipe: "lost".into(),
            why: "no".into(),
            models: vec![ModelId::try_new("org/a").unwrap()],
            services: vec![],
            service_models: vec![],
            left_alone: vec![],
        }]
    };
    let live = live_of(&old, Some(F));
    let ask = |p: &Placed, live: &[Live]| {
        let mut pl = plan(p, live);
        pl.refuse(refused(), p, live, &BTreeMap::new());
        pl
    };
    assert_eq!(plan(&p, &live).items[0].action, Action::Update);
    let pl = ask(&p, &live);
    assert!(pl.items.is_empty(), "{:?}", pl.items);
    assert_eq!(pl.refused[0].left_alone, std::slice::from_ref(&name));
    let [w] = &pl.waiting[..] else {
        panic!("{:?}", pl.waiting)
    };
    assert_eq!(w.name, name);
    assert_eq!(
        w.why,
        "is to be changed (spec differs), and stays as it runs as long as recipe lost, which needs it, is refused"
    );
    // unchanged it is kept, and named all the same
    let pl = ask(&old, &live);
    assert_eq!(pl.items[0].action, Action::Keep);
    assert_eq!(pl.refused[0].left_alone, std::slice::from_ref(&name));
    assert!(pl.waiting.is_empty());
    // one that is dead does no work for anybody: it is replaced
    let mut dead = live.clone();
    dead[0].state = ContainerState::Exited { code: 1 };
    let pl = ask(&p, &dead);
    assert!(pl.waiting.is_empty() && pl.items.iter().any(|i| i.action != Action::Keep));
    // it would move away, and a new one is to have its port
    let mut moved = placed("v/v:1", 8301, "0.4");
    let mut new = moved.deployments[0].clone();
    new.name = DeploymentName::try_new("vllm-org-b-0").unwrap();
    new.placement.port = old.deployments[0].placement.port;
    moved.deployments.push(new.clone());
    let pl = ask(&moved, &live);
    assert!(pl.items.is_empty(), "{:?}", pl.items);
    let why = &pl.waiting.iter().find(|w| w.name == new.name).unwrap().why;
    assert!(why.contains(&format!("which {name} has")), "{why}");
}
