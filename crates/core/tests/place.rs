use archaic_deploy_core::*;

const D: &str = "sha256:d825baf9ce4b1b6bfc5ecc7b79880c7e6748c65a72d697ce3d47607aafa84c6e";
const OD: &str = "policies:\n  - {service: vllm, model: org/b, policy: {kind: on_demand, idle_stop_minutes: 30}}\n";

fn fleet(gpus: &str, extra: &str) -> FleetFile {
    FleetFile::from_yaml(&format!(
        "fleet: f\nlive_recipes: [r0, r1, r2, r3]\nhosts:\n  gpu1:\n    kind: agent\n    url: \"http://10.0.0.5:7070\"\n    key_env: K\n    gpus: [{gpus}]\n    bind: 10.0.0.5\n    ports: {{from: 8300, to: 8305}}\n    mount_roots: [/models]\n{extra}"
    ))
    .unwrap()
}

fn cat(entries: &str) -> Catalogue {
    Catalogue::from_yaml(&format!("vllm:\n{entries}")).unwrap()
}

fn vllm(model: &str, tiers: &str, replicas: u32, _policy: &str, extra: &str) -> String {
    format!(
        "  {model}:\n    image: \"v/v:1@{D}\"\n    default_max_model_len: 4096\n    fractions: {tiers}\n    replicas: {replicas}\n{extra}"
    )
}

fn want(c: &Catalogue, f: &FleetFile, models: &[(&str, Option<u64>)]) -> Vec<Wanted> {
    let ms: Vec<String> = models
        .iter()
        .enumerate()
        .map(|(i, (m, ctx))| {
            let ctx = ctx.map_or(String::new(), |c| format!(r#","min_context":{c}"#));
            format!(r#""k{i}":{{"model":"{m}"{ctx}}}"#)
        })
        .collect();
    // keys other than "vllm" are refused, so one recipe per model
    let rs: Vec<RecipeReqs> = ms
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let m = m.replacen(&format!("k{i}"), "vllm", 1);
            RecipeReqs::from_json(&format!(r#"{{"recipe":"r{i}","models":{{{m}}}}}"#)).unwrap()
        })
        .collect();
    derive(&rs, c, f).unwrap()
}

fn free(d: &Deployment) -> (String, u32, u16) {
    (
        d.name.to_string(),
        d.placement.gpu,
        d.placement.port.into_inner(),
    )
}

#[test]
fn ffd_fills_the_card_then_the_next() {
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "",
    );
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.75}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/b",
        "[{min_card_mib: 1, fraction: 0.25}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/c",
        "[{min_card_mib: 1, fraction: 0.5}]",
        1,
        "always_on",
        "",
    )));
    let w = want(&c, &f, &[("org/a", None), ("org/b", None), ("org/c", None)]);
    let p = place(&w, &f, &[]).unwrap();
    let gpu = |n: &str| {
        p.deployments
            .iter()
            .find(|d| d.name.as_ref().contains(n))
            .unwrap()
            .placement
            .gpu
    };
    // a (750) then c (500) does not fit beside it, so c opens card 1; b (250) best-fits card 0 (250 left, card 1 has 500).
    assert_eq!((gpu("-a-"), gpu("-c-"), gpu("-b-")), (0, 1, 0));
    assert_eq!(p.budgets[0].always_on_mib, 1000);
    assert_eq!(p.budgets[1].always_on_mib, 500);
}

#[test]
fn pin_wins_and_reserves_its_port() {
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "pins:\n  - {service: vllm, model: org/b, host: gpu1, gpu: 1, port: 8300}\n",
    );
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.3}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/b",
        "[{min_card_mib: 1, fraction: 0.3}]",
        1,
        "always_on",
        "",
    )));
    let w = want(&c, &f, &[("org/a", None), ("org/b", None)]);
    let p = place(&w, &f, &[]).unwrap();
    let b = p
        .deployments
        .iter()
        .find(|d| d.name.as_ref().contains("-b-"))
        .unwrap();
    let a = p
        .deployments
        .iter()
        .find(|d| d.name.as_ref().contains("-a-"))
        .unwrap();
    assert_eq!((b.placement.gpu, b.placement.port.into_inner()), (1, 8300));
    // Best fit: card 1 has less room left beside the pin, and a still fits there.
    assert_eq!((a.placement.gpu, a.placement.port.into_inner()), (1, 8301));
}

#[test]
fn running_placement_is_kept_when_it_still_fits() {
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "",
    );
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.3}]",
        2,
        "always_on",
        "",
    ) + &vllm(
        "org/b",
        "[{min_card_mib: 1, fraction: 0.6}]",
        1,
        "always_on",
        "",
    )));
    let w = want(&c, &f, &[("org/a", None), ("org/b", None)]);
    let first = place(&w, &f, &[]).unwrap();
    assert_eq!(first, place(&w, &f, &[]).unwrap());
    let again = place(&w, &f, &first.deployments).unwrap();
    assert_eq!(first, again);
    // A running deployment on a card with a port other than the lowest stays put.
    let mut cur = first.deployments.clone();
    cur[0].placement.gpu = 1;
    cur[0].placement.port = Port::try_new(8305).unwrap();
    let kept = place(&w, &f, &cur).unwrap();
    assert_eq!(
        free(&kept.deployments[0]),
        (cur[0].name.to_string(), 1, 8305)
    );
}

#[test]
fn too_big_names_shortfall() {
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 800}",
        "",
    );
    let c = cat(&vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.9}]",
        1,
        "always_on",
        "",
    ));
    let c = Catalogue::from_yaml(&format!(
        "services:\n  pero:\n    image: \"p/p:1@{D}\"\n    gpu_memory_mib: 1500\n"
    ))
    .unwrap()
    .overlay(c);
    let rs = [
        RecipeReqs::from_json(r#"{"recipe":"r","services":{"pero":{"concurrency":1}}}"#).unwrap(),
    ];
    let w = derive(&rs, &c, &f).unwrap();
    match place(&w, &f, &[]) {
        Err(PlaceError::DoesNotFit {
            name,
            needs_mib,
            best_remaining_mib,
            short_by_mib,
        }) => {
            assert_eq!(name.as_ref(), "pero-0");
            assert_eq!(
                (needs_mib, best_remaining_mib, short_by_mib),
                (1500, 1000, 500)
            );
        }
        e => panic!("{e:?}"),
    }
}

#[test]
fn cards_that_fit_only_if_pins_are_ignored_are_an_error() {
    let f = fleet(
        "{index: 0, total_mib: 1000}",
        "pins:\n  - {service: vllm, model: org/a, host: gpu1}\n",
    );
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.7}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/b",
        "[{min_card_mib: 1, fraction: 0.5}]",
        1,
        "always_on",
        "",
    )));
    let w = want(&c, &f, &[("org/a", None), ("org/b", None)]);
    match place(&w, &f, &[]) {
        Err(PlaceError::DoesNotFit {
            name,
            needs_mib,
            best_remaining_mib,
            short_by_mib,
        }) => {
            assert!(name.as_ref().contains("-b-"));
            assert_eq!(
                (needs_mib, best_remaining_mib, short_by_mib),
                (500, 300, 200)
            );
        }
        e => panic!("{e:?}"),
    }
    // A pin that cannot fit is a PinConflict naming the shortfall.
    let f = fleet(
        "{index: 0, total_mib: 1000}",
        "pins:\n  - {service: vllm, model: org/a, host: gpu1}\n  - {service: vllm, model: org/b, host: gpu1}\n",
    );
    match place(&w, &f, &[]) {
        Err(PlaceError::PinConflict { reason, .. }) => assert!(reason.contains("short by 200 MiB")),
        e => panic!("{e:?}"),
    }
}

#[test]
fn on_demand_is_reported_fits_when_started_not_reserved() {
    let f = fleet("{index: 0, total_mib: 1000}", OD);
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.75}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/b",
        "[{min_card_mib: 1, fraction: 0.25}]",
        1,
        "on_demand",
        "",
    )));
    let w = want(&c, &f, &[("org/a", None), ("org/b", None)]);
    let p = place(&w, &f, &[]).unwrap();
    assert_eq!(p.budgets[0].always_on_mib, 750);
    assert_eq!(p.budgets[0].on_demand.len(), 1);
    assert_eq!(p.budgets[0].on_demand[0].1, 250);
    assert!(p.budgets[0].on_demand[0].2);
    // Bigger than what the always-on set leaves: an error, not a silent drop.
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.875}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/b",
        "[{min_card_mib: 1, fraction: 0.25}]",
        1,
        "on_demand",
        "",
    )));
    let w = want(&c, &f, &[("org/a", None), ("org/b", None)]);
    assert!(matches!(
        place(&w, &f, &[]),
        Err(PlaceError::DoesNotFit {
            short_by_mib: 125,
            ..
        })
    ));
}

#[test]
fn vllm_fractions_per_card_never_exceed_one() {
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 2000}",
        "",
    );
    // Tiers are by value: the 2000 card takes the 0.4 tier, the 1000 card the 0.5 tier.
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.5}, {min_card_mib: 2000, fraction: 0.4}]",
        4,
        "always_on",
        "",
    )));
    let w = want(&c, &f, &[("org/a", Some(8192))]);
    let p = place(&w, &f, &[]).unwrap();
    for g in [0, 1] {
        let sum: f64 = p
            .deployments
            .iter()
            .filter(|d| d.placement.gpu == g)
            .map(|d| match &d.settings {
                Settings::Vllm(v) => f64::from(v.gpu_memory_utilization.into_inner()),
                _ => 0.0,
            })
            .sum();
        assert!(sum <= 1.0 + 1e-6, "card {g}: {sum}");
    }
    let Settings::Vllm(v) = &p.deployments[0].settings else {
        panic!()
    };
    assert_eq!(v.max_model_len.into_inner(), 8192);
    let by_gpu = |g| {
        p.deployments
            .iter()
            .filter(|d| d.placement.gpu == g)
            .count()
    };
    assert_eq!((by_gpu(0), by_gpu(1)), (2, 2));
}

#[test]
fn ports_come_from_the_host_range_and_mounts_stay_in_roots() {
    let f = fleet("{index: 0, total_mib: 1000}", "");
    let c = cat(&vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.2}]",
        3,
        "always_on",
        "",
    ));
    let w = want(&c, &f, &[("org/a", None)]);
    let p = place(&w, &f, &[]).unwrap();
    let ports: Vec<u16> = p
        .deployments
        .iter()
        .map(|d| d.placement.port.into_inner())
        .collect();
    assert_eq!(ports, [8300, 8301, 8302]);
    assert!(
        p.deployments
            .iter()
            .all(|d| d.placement.bind.ip().to_string() == "10.0.0.5")
    );
    let mount = "    mounts:\n      - {host_path: /elsewhere/m, container_path: /m}\n";
    let c = cat(&vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.2}]",
        1,
        "always_on",
        mount,
    ));
    let w = want(&c, &f, &[("org/a", None)]);
    assert!(matches!(
        place(&w, &f, &[]),
        Err(PlaceError::MountOutsideRoots { .. })
    ));
    let mount = "    mounts:\n      - {host_path: /models/m, container_path: /m}\n";
    let c = cat(&vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.2}]",
        1,
        "always_on",
        mount,
    ));
    assert!(place(&want(&c, &f, &[("org/a", None)]), &f, &[]).is_ok());
}

#[test]
fn shortfall_is_reported_for_one_card() {
    // Card A: need 900 (tier 0.9), room 100 after an always-on 0.9... use two cards of
    // different size and a tier per size, so need differs per card.
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 4000}",
        "",
    );
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.875}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/b",
        "[{min_card_mib: 1, fraction: 0.5}, {min_card_mib: 4000, fraction: 0.75}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/c",
        "[{min_card_mib: 1, fraction: 0.5}, {min_card_mib: 4000, fraction: 0.75}]",
        1,
        "always_on",
        "",
    )));
    // a takes card 0 (875, room 125); b fits only card 1 (3000, room 1000); c: card 0 needs 500
    // with room 125 (short 375), card 1 needs 3000 with room 1000 (short 2000).
    let w = want(&c, &f, &[("org/a", None), ("org/b", None), ("org/c", None)]);
    match place(&w, &f, &[]) {
        Err(PlaceError::DoesNotFit {
            name,
            needs_mib,
            best_remaining_mib,
            short_by_mib,
        }) => {
            assert!(name.as_ref().contains("-c-"));
            assert_eq!(
                (needs_mib, best_remaining_mib, short_by_mib),
                (500, 125, 375)
            );
        }
        e => panic!("{e:?}"),
    }
}

#[test]
fn replan_with_on_demand_running_still_fits_always_on() {
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        OD,
    );
    let c = cat(&(vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.75}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/b",
        "[{min_card_mib: 1, fraction: 0.25}]",
        1,
        "on_demand",
        "",
    ) + &vllm(
        "org/d",
        "[{min_card_mib: 1, fraction: 0.5}]",
        1,
        "always_on",
        "",
    ) + &vllm(
        "org/e",
        "[{min_card_mib: 1, fraction: 0.5}]",
        1,
        "always_on",
        "",
    )));
    let w = want(
        &c,
        &f,
        &[
            ("org/a", None),
            ("org/b", None),
            ("org/d", None),
            ("org/e", None),
        ],
    );
    let first = place(&w, &f, &[]).unwrap();
    // b runs on card 1 now, where the always-on set needs the room: it must move, not block.
    let mut cur: Vec<Deployment> = first
        .deployments
        .iter()
        .filter(|d| d.name.as_ref().contains("-b-"))
        .cloned()
        .collect();
    let b = &mut cur[0];
    b.placement.gpu = 1;
    b.placement.port = Port::try_new(8305).unwrap();
    assert_eq!(place(&w, &f, &cur).unwrap(), first);
}

#[test]
fn a_port_pin_needs_a_replica_to_say_which() {
    let f = fleet(
        "{index: 0, total_mib: 1000}",
        "pins:\n  - {service: vllm, model: org/a, host: gpu1, port: 8300}\n",
    );
    let c = cat(&vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.25}]",
        2,
        "always_on",
        "",
    ));
    let w = want(&c, &f, &[("org/a", None)]);
    match place(&w, &f, &[]) {
        Err(PlaceError::PinConflict { reason, .. }) => {
            assert_eq!(reason, "pin with port matches 2 replicas; add replica:");
        }
        e => panic!("{e:?}"),
    }
}

const Z: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

/// A node host `cpu1` (no cards) and a second `cpu2`, optionally draining.
fn cpu_fleet(drain1: bool) -> FleetFile {
    let host = |n: &str, d: bool| {
        format!(
            "  {n}:\n    kind: node\n    gpus: []\n    bind: 127.0.0.1\n    ports: {{from: 8300, to: 8305}}\n    draining: {d}\n"
        )
    };
    FleetFile::from_yaml(&format!(
        "fleet: f\nhosts:\n{}{}",
        host("cpu1", drain1),
        host("cpu2", false)
    ))
    .unwrap()
}

fn svc_wanted(f: &FleetFile, kind: &str, mib: u32) -> Vec<Wanted> {
    let c = Catalogue::from_layers(&[format!(
        "services:\n  {kind}:\n    image: \"reg.test/s@{Z}\"\n    gpu_memory_mib: {mib}\n"
    )])
    .unwrap();
    let r = RecipeReqs::from_json(&format!(
        r#"{{"recipe":"a","models":{{}},"services":{{"{kind}":{{"concurrency":1}}}}}}"#
    ))
    .unwrap();
    derive(&[r], &c, f).unwrap()
}

#[test]
fn zero_mib_service_places_on_cpu_node() {
    let f = cpu_fleet(false);
    let p = place(&svc_wanted(&f, "kraken", 0), &f, &[]).unwrap();
    assert_eq!(p.deployments[0].placement.host.as_ref(), "cpu1");
    assert!(p.deployments[0].placement.cpu_only);
    assert!(p.budgets.is_empty());
    let spec = container_spec(&p.deployments[0], None).unwrap();
    assert!(spec.cpu_only);
}

#[test]
fn gpu_service_never_places_on_cpu_node() {
    let f = cpu_fleet(false);
    let e = place(&svc_wanted(&f, "pero", 2500), &f, &[]).unwrap_err();
    assert!(matches!(e, PlaceError::NoCards { .. }), "{e}");
}

#[test]
fn draining_host_takes_nothing_gpu_or_cpu() {
    let f = cpu_fleet(true);
    let p = place(&svc_wanted(&f, "kraken", 0), &f, &[]).unwrap();
    assert_eq!(p.deployments[0].placement.host.as_ref(), "cpu2");
}

fn three_models(a: &str, b: &str, small: &str) -> Catalogue {
    cat(&(vllm("org/a", a, 1, "always_on", "")
        + &vllm("org/b", b, 1, "always_on", "")
        + &vllm("org/s", small, 1, "always_on", "")))
}

fn gpu_of(p: &Placed, n: &str) -> u32 {
    p.deployments
        .iter()
        .find(|d| d.name.as_ref().contains(n))
        .unwrap()
        .placement
        .gpu
}

#[test]
fn best_fit_packs_a_small_service_onto_the_fuller_card() {
    // a (600) pinned on card 1, b (300) on card 0: card 1 has 400 left, card 0 700.
    // s (200) goes to card 1, the fuller one that still fits; first fit would take card 0.
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "pins:\n  - {service: vllm, model: org/a, host: gpu1, gpu: 1}\n  - {service: vllm, model: org/b, host: gpu1, gpu: 0}\n",
    );
    let c = three_models(
        "[{min_card_mib: 1, fraction: 0.6}]",
        "[{min_card_mib: 1, fraction: 0.3}]",
        "[{min_card_mib: 1, fraction: 0.2}]",
    );
    let w = want(&c, &f, &[("org/a", None), ("org/b", None), ("org/s", None)]);
    let p = place(&w, &f, &[]).unwrap();
    assert_eq!(
        (gpu_of(&p, "-a-"), gpu_of(&p, "-b-"), gpu_of(&p, "-s-")),
        (1, 0, 1)
    );
    // Equal room on both cards: the tie goes to the lower GPU index.
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "",
    );
    let c = cat(&vllm(
        "org/s",
        "[{min_card_mib: 1, fraction: 0.2}]",
        1,
        "always_on",
        "",
    ));
    let p = place(&want(&c, &f, &[("org/s", None)]), &f, &[]).unwrap();
    assert_eq!(gpu_of(&p, "-s-"), 0);
}

#[test]
fn best_fit_does_not_move_a_running_service() {
    // s runs on card 1, the emptier one; best fit alone would put it on card 0.
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "pins:\n  - {service: vllm, model: org/a, host: gpu1, gpu: 0}\n  - {service: vllm, model: org/b, host: gpu1, gpu: 1}\n",
    );
    let c = three_models(
        "[{min_card_mib: 1, fraction: 0.6}]",
        "[{min_card_mib: 1, fraction: 0.3}]",
        "[{min_card_mib: 1, fraction: 0.2}]",
    );
    let w = want(&c, &f, &[("org/a", None), ("org/b", None), ("org/s", None)]);
    let fresh = place(&w, &f, &[]).unwrap();
    let mut cur: Vec<Deployment> = fresh
        .deployments
        .iter()
        .filter(|d| d.name.as_ref().contains("-s-"))
        .cloned()
        .collect();
    cur[0].placement.gpu = 1;
    cur[0].placement.port = Port::try_new(8304).unwrap();
    let p = place(&w, &f, &cur).unwrap();
    let s = p
        .deployments
        .iter()
        .find(|d| d.name.as_ref().contains("-s-"))
        .unwrap();
    assert_eq!((s.placement.gpu, s.placement.port.into_inner()), (1, 8304));
}

#[test]
fn a_pin_wins_over_best_fit() {
    // s is pinned to card 1; unpinned, best fit puts it beside a (600) on card 0.
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "pins:\n  - {service: vllm, model: org/s, host: gpu1, gpu: 1}\n",
    );
    let c = three_models(
        "[{min_card_mib: 1, fraction: 0.6}]",
        "[{min_card_mib: 1, fraction: 0.6}]",
        "[{min_card_mib: 1, fraction: 0.2}]",
    );
    let w = want(&c, &f, &[("org/a", None), ("org/s", None)]);
    let p = place(&w, &f, &[]).unwrap();
    assert_eq!(gpu_of(&p, "-s-"), 1);
    // Without the pin, s joins a on card 0.
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "",
    );
    let p = place(&w, &f, &[]).unwrap();
    assert_eq!((gpu_of(&p, "-a-"), gpu_of(&p, "-s-")), (0, 0));
}

#[test]
fn place_checked_accepts_a_cpu_node_placement() {
    let f = cpu_fleet(false);
    let (file, p) = place_checked(&svc_wanted(&f, "kraken", 0), &f, &[], &[]).unwrap();
    assert!(p.deployments[0].placement.cpu_only);
    assert_eq!(file.deployments.len(), 1);
}

#[test]
fn on_demand_goes_to_the_card_with_the_most_room() {
    // a (600, always-on) pinned on card 0; two on-demand deployments both go to card 1.
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        "pins:\n  - {service: vllm, model: org/a, host: gpu1, gpu: 0}\npolicies:\n  - {service: vllm, model: org/b, policy: {kind: on_demand, idle_stop_minutes: 30}}\n  - {service: vllm, model: org/s, policy: {kind: on_demand, idle_stop_minutes: 30}}\n",
    );
    let c = three_models(
        "[{min_card_mib: 1, fraction: 0.6}]",
        "[{min_card_mib: 1, fraction: 0.3}]",
        "[{min_card_mib: 1, fraction: 0.2}]",
    );
    let w = want(&c, &f, &[("org/a", None), ("org/b", None), ("org/s", None)]);
    let p = place(&w, &f, &[]).unwrap();
    assert_eq!(
        (gpu_of(&p, "-a-"), gpu_of(&p, "-b-"), gpu_of(&p, "-s-")),
        (0, 1, 1)
    );
}

#[test]
fn an_on_demand_service_asking_no_card_memory_goes_to_the_cpu_node() {
    let f = FleetFile::from_yaml(
        "fleet: f\nhosts:\n  cpu1:\n    kind: node\n    gpus: []\n    bind: 127.0.0.1\n    ports: {from: 8300, to: 8305}\n  gpu1:\n    kind: node\n    gpus: [{index: 0, total_mib: 1000}]\n    bind: 127.0.0.1\n    ports: {from: 8300, to: 8305}\n",
    )
    .unwrap();
    let w = svc_wanted(&f, "kraken", 0);
    assert_eq!(w[0].policy.kind, PolicyKind::OnDemand);
    let p = place(&w, &f, &[]).unwrap();
    assert_eq!(p.deployments[0].placement.host.as_ref(), "cpu1");
}

#[test]
fn deployment_placeholder_gives_each_replica_its_own_directory() {
    let f = fleet("{index: 0, total_mib: 1000}", "");
    let mounts = "    mounts:\n      - {host_path: \"/models/work/{deployment}\", container_path: /w, read_only: false}\n      - {host_path: /models/m, container_path: /m}\n";
    let c = cat(&vllm(
        "org/a",
        "[{min_card_mib: 1, fraction: 0.2}]",
        3,
        "always_on",
        mounts,
    ));
    let p = place(&want(&c, &f, &[("org/a", None)]), &f, &[]).unwrap();
    let paths: Vec<(String, String)> = p
        .deployments
        .iter()
        .map(|d| {
            let Settings::Vllm(v) = &d.settings else {
                unreachable!()
            };
            (d.name.to_string(), v.mounts[0].host_path.clone())
        })
        .collect();
    assert_eq!(paths.len(), 3);
    for (name, path) in &paths {
        assert_eq!(path, &format!("/models/work/{name}"));
    }
    // A path without the placeholder is left as it is.
    let Settings::Vllm(v) = &p.deployments[0].settings else {
        unreachable!()
    };
    assert_eq!(v.mounts[1].host_path, "/models/m");
}

#[test]
fn an_unknown_mount_placeholder_is_refused() {
    let mounts = "    mounts:\n      - {host_path: \"/models/{replica}\", container_path: /w}\n";
    let e = Catalogue::from_yaml(&format!(
        "vllm:\n{}",
        vllm(
            "org/a",
            "[{min_card_mib: 1, fraction: 0.2}]",
            1,
            "always_on",
            mounts
        )
    ))
    .unwrap_err();
    assert!(
        e.to_string().contains("only placeholder is {deployment}"),
        "{e}"
    );
}

/// A container of `name` on `host` that has this port.
fn on(host: &str, name: &str, port: u16) -> Live {
    Live {
        host: HostName::try_new(host).unwrap(),
        id: ContainerId(format!("c-{name}")),
        deployment: DeploymentName::try_new(name).unwrap(),
        name: String::new(),
        state: ContainerState::Running,
        spec_hash: None,
        fleet: Some("f".into()),
        image: String::new(),
        port: Some(port),
    }
}

#[test]
fn a_new_service_gets_no_port_that_a_running_container_still_has() {
    let f = cpu_fleet(true);
    let w = svc_wanted(&f, "kraken", 0);
    let port = |live: &[Live]| {
        let p = place_beside(&w, &f, &[], live).unwrap();
        p.deployments[0].placement.port.into_inner()
    };
    assert_eq!(port(&[]), 8300);
    assert_eq!(
        port(&[on("cpu2", "old-0", 8300), on("cpu2", "old-1", 8301)]),
        8302
    );
    // one on another machine is not in the way, and one that does not run and is not wanted has no port to lose
    assert_eq!(port(&[on("cpu1", "old-0", 8300)]), 8300);
    let mut dead = on("cpu2", "old-0", 8300);
    dead.state = ContainerState::Exited { code: 1 };
    assert_eq!(port(&[dead]), 8300);
    // somebody else's is found and named by the plan, as before
    let mut foreign = on("cpu2", "old-0", 8300);
    foreign.fleet = None;
    assert_eq!(port(&[foreign]), 8300);
    // no port is free: the plan says so
    let all: Vec<_> = (8300..=8305)
        .map(|p| on("cpu2", &format!("old-{p}"), p))
        .collect();
    let e = place_beside(&w, &f, &[], &all).unwrap_err();
    assert!(matches!(e, PlaceError::PortsExhausted { .. }), "{e}");
    assert!(e.to_string().contains("still run"), "{e}");
}

/// The range is just as large as what runs: a change is planned all the same, on the port of the one it replaces.
#[test]
fn a_change_in_a_full_range_takes_the_port_it_has() {
    let f = cpu_fleet(true);
    let w = svc_wanted(&f, "kraken", 0);
    let mut all: Vec<_> = (8300..=8305)
        .map(|p| on("cpu2", &format!("old-{p}"), p))
        .collect();
    all[3] = on("cpu2", "kraken-0", 8303);
    let p = place_beside(&w, &f, &[], &all).unwrap();
    assert_eq!(p.deployments[0].placement.port.into_inner(), 8303);
    let plan = make_plan("f", &p, &all, None, &Default::default()).unwrap();
    let it = plan
        .items
        .iter()
        .find(|i| i.name.as_ref() == "kraken-0")
        .unwrap();
    assert_eq!(it.interrupts, Some(Interrupts::SamePort));
}

/// With the same content it is the same container. With another one it is to run beside the old one, so it needs a port of its own.
#[test]
fn a_service_keeps_the_port_of_its_container_and_a_change_gets_one_of_its_own() {
    let f = cpu_fleet(true);
    let w = svc_wanted(&f, "kraken", 0);
    let port = |live: &[Live]| {
        let p = place_beside(&w, &f, &[], live).unwrap();
        p.deployments[0].placement.port.into_inner()
    };
    let mut d = place(&w, &f, &[]).unwrap().deployments.remove(0);
    d.placement.port = Port::try_new(8304).unwrap();
    let mut own = on("cpu2", "kraken-0", 8304);
    own.spec_hash = Some(spec_hash(&container_spec(&d, None).unwrap()).unwrap());
    assert_eq!(port(&[own.clone()]), 8304);
    own.state = ContainerState::Exited { code: 1 };
    assert_eq!(port(&[own]), 8304);
    // another content on the lowest port: the next one, or the same when nothing holds it any more
    let mut old = on("cpu2", "kraken-0", 8300);
    assert_eq!(port(&[old.clone()]), 8301);
    old.state = ContainerState::Exited { code: 1 };
    assert_eq!(port(&[old]), 8300);
    // of another machine
    assert_eq!(port(&[on("cpu1", "kraken-0", 8300)]), 8300);
}

/// A new name must not take the port of a wanted one that is dead right now: that one comes back to it.
#[test]
fn a_dead_wanted_one_keeps_its_port_from_a_new_name() {
    let f = cpu_fleet(true);
    let mut w = svc_wanted(&f, "gridsep", 0);
    w.extend(svc_wanted(&f, "kraken", 0));
    let mut own = on("cpu2", "kraken-0", 8300);
    own.state = ContainerState::Exited { code: 1 };
    let p = place_beside(&w, &f, &[], &[own]).unwrap();
    let at = |n: &str| {
        let d = p.deployments.iter().find(|d| d.name.as_ref() == n);
        d.unwrap().placement.port.into_inner()
    };
    assert_eq!((at("gridsep-0"), at("kraken-0")), (8301, 8300));
}

/// Two services that run on demand are not put on one card when another card takes them apart: both can be awake then. Where no card does, they share one, as before.
#[test]
fn on_demand_services_are_put_on_cards_where_they_fit_together() {
    let od = "policies:\n  - {service: kraken, policy: {kind: on_demand, idle_stop_minutes: 30}}\n  - {service: pero, policy: {kind: on_demand, idle_stop_minutes: 30}}\n";
    let c = Catalogue::from_layers(&[format!(
        "services:\n  kraken:\n    image: \"reg.test/k@{Z}\"\n    gpu_memory_mib: 600\n    replicas: 1\n    mounts: []\n  pero:\n    image: \"reg.test/p@{Z}\"\n    gpu_memory_mib: 600\n    replicas: 1\n    mounts: []\n"
    )])
    .unwrap();
    let r = RecipeReqs::from_json(
        r#"{"recipe":"a","models":{},"services":{"kraken":{"concurrency":1},"pero":{"concurrency":1}}}"#,
    )
    .unwrap();
    // two cards: apart
    let f = fleet(
        "{index: 0, total_mib: 1000}, {index: 1, total_mib: 1000}",
        od,
    );
    let p = place(&derive(std::slice::from_ref(&r), &c, &f).unwrap(), &f, &[]).unwrap();
    assert_eq!(p.deployments.len(), 2);
    assert_ne!(
        p.deployments[0].placement.gpu,
        p.deployments[1].placement.gpu
    );
    // one card: together, each fits alone, as before
    let f = fleet("{index: 0, total_mib: 1000}", od);
    let p = place(&derive(&[r], &c, &f).unwrap(), &f, &[]).unwrap();
    assert_eq!(
        p.deployments[0].placement.gpu,
        p.deployments[1].placement.gpu
    );
    assert_eq!(p.budgets[0].on_demand.len(), 2);
}
