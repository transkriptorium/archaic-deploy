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

#[test]
fn a_dead_container_is_replaced_unless_it_sleeps_until_needed() {
    let mut p = placed("v/v:1", 8300, "0.5");
    let mut live = live_of(&p, Some(F));
    live[0].state = ContainerState::Exited { code: 128 };
    // as Docker tells of a container that does not run
    live[0].port = None;
    let pl = plan(&p, &live);
    assert_eq!(actions(&pl), [Action::Update]);
    assert_eq!(pl.items[0].reason, "its container does not run");
    assert_eq!(pl.items[0].container, Some(live[0].id.clone()));
    assert!(pl.warnings.is_empty(), "{:?}", pl.warnings);

    p.deployments[0].policy.kind = PolicyKind::OnDemand;
    assert_eq!(actions(&plan(&p, &live)), [Action::Keep]);
    // it was moved and died: its source still does the work
    let mut source = live_of(&p, Some(F)).remove(0);
    source.host = HostName::try_new("gpu0").unwrap();
    source.id = ContainerId("source".into());
    live.push(source);
    assert_eq!(actions(&plan(&p, &live)), [Action::Delete, Action::Update]);
}
