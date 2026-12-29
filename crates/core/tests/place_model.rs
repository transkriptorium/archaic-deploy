//! One more deployment that runs a model, added without a plan: where it goes, and when it is refused.

use std::collections::BTreeSet;

use archaic_deploy_core::*;
use serde_json::json;

const IMAGE: &str = "r/h@sha256:1111111111111111111111111111111111111111111111111111111111111111";
const A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SLOT: &str =
    "    model: {tasks: [t], formats: [torch], path: /model, args: [\"--model\", \"{path}\"]}\n";

fn cat(gpu: u32) -> Catalogue {
    Catalogue::from_yaml(&format!(
        "services:\n  splitter:\n    image: \"{IMAGE}\"\n    gpu_memory_mib: {gpu}\n{SLOT}"
    ))
    .unwrap()
}

fn host(name: &str, root: &str) -> String {
    format!(
        "  {name}:\n    kind: node\n    gpus: []\n    bind: 127.0.0.1\n    ports: {{from: 8300, to: 8301}}\n    mount_roots: []\n{root}"
    )
}

fn fleet(hosts: &[String]) -> FleetFile {
    FleetFile::from_yaml(&format!("fleet: f\nhosts:\n{}", hosts.concat())).unwrap()
}

fn wanted(c: &Catalogue, f: &FleetFile, models: &[(&str, &str)]) -> Vec<Wanted> {
    let m: serde_json::Map<_, _> = models
        .iter()
        .enumerate()
        .map(|(i, (m, d))| {
            (
                format!("k{i}"),
                json!({"service": "splitter", "model": m, "digest": d}),
            )
        })
        .collect();
    let r: RecipeReqs =
        serde_json::from_value(json!({"recipe": "r", "service_models": m})).unwrap();
    derive(&[r], c, f).unwrap()
}

fn told(f: &FleetFile, have: &[Deployment]) -> Told {
    Told::read(f, |h| {
        Some(
            have.iter()
                .filter(|d| d.placement.host == *h)
                .cloned()
                .collect(),
        )
    })
    .unwrap()
}

fn up(f: &FleetFile) -> BTreeSet<HostName> {
    f.hosts.keys().cloned().collect()
}

#[test]
fn a_model_goes_to_the_first_machine_that_keeps_models_and_only_adds_itself() {
    let f = fleet(&[host("n1", ""), host("n2", "    model_root: /srv/weights\n")]);
    let w = wanted(&cat(0), &f, &[("m@1", A)]);
    let (item, d) = place_model(&w[0], &f, &told(&f, &[]), &[], &up(&f), 12).unwrap();
    // n1 keeps no models
    assert_eq!(d.placement.host.as_ref(), "n2");
    assert_eq!(
        (item.action, item.name.clone()),
        (Action::Create, d.name.clone())
    );
    let Settings::Service(s) = &d.settings else {
        panic!()
    };
    assert_eq!(
        s.mounts.last().unwrap().host_path,
        format!("/srv/weights/sha256-{}", &A[7..])
    );
    assert!(d.placement.cpu_only);
}

#[test]
fn the_next_model_takes_the_next_port_and_a_full_machine_says_so() {
    let f = fleet(&[host("n1", "    model_root: /srv/weights\n")]);
    let c = cat(0);
    let one = wanted(&c, &f, &[("m@1", A)]);
    let (_, first) = place_model(&one[0], &f, &told(&f, &[]), &[], &up(&f), 2).unwrap();
    let two = wanted(&c, &f, &[("m@2", B)]);
    let (_, second) = place_model(
        &two[0],
        &f,
        &told(&f, std::slice::from_ref(&first)),
        &[],
        &up(&f),
        2,
    )
    .unwrap();
    assert_ne!(first.placement.port, second.placement.port);
    // two of them there, the most it may
    let three = wanted(&c, &f, &[("m@3", A)]);
    let e = place_model(&three[0], &f, &told(&f, &[first, second]), &[], &up(&f), 2).unwrap_err();
    assert!(e.to_string().contains("2 models already"), "{e}");
}

#[test]
fn what_cannot_take_it_is_named() {
    let f = fleet(&[host("n1", "    model_root: /srv/weights\n")]);
    let w = wanted(&cat(0), &f, &[("m@1", A)]);
    // it does not answer
    let e = place_model(&w[0], &f, &told(&f, &[]), &[], &BTreeSet::new(), 12).unwrap_err();
    assert!(e.to_string().contains("does not answer"), "{e}");
    // there already
    let (_, d) = place_model(&w[0], &f, &told(&f, &[]), &[], &up(&f), 12).unwrap();
    let e = place_model(&w[0], &f, &told(&f, &[d]), &[], &up(&f), 12).unwrap_err();
    assert!(e.to_string().contains("there already"), "{e}");
    // a service that needs a card is for an administrator's plan
    let g = wanted(&cat(2000), &f, &[("m@1", A)]);
    let e = place_model(&g[0], &f, &told(&f, &[]), &[], &up(&f), 12).unwrap_err();
    assert!(e.to_string().contains("needs a card"), "{e}");
}
