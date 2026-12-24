use archaic_deploy_core::*;

const D: &str = "sha256:d825baf9ce4b1b6bfc5ecc7b79880c7e6748c65a72d697ce3d47607aafa84c6e";
const QWEN: &str = "Qwen/Qwen3-VL-8B-Instruct";

fn fleet(extra: &str) -> FleetFile {
    FleetFile::from_yaml(&format!(
        "fleet: f\nhosts:\n  gpu1:\n    kind: agent\n    url: \"http://10.0.0.5:7070\"\n    key_env: K\n    gpus: [{{index: 0, total_mib: 49152}}]\n    bind: 10.0.0.5\n    ports: {{from: 8300, to: 8499}}\n{extra}"
    ))
    .unwrap()
}

fn reqs(recipe: &str, ctx: &str, svc: &str) -> RecipeReqs {
    RecipeReqs::from_json(&format!(
        r#"{{"recipe":"{recipe}","models":{{"vllm":{{"model":"{QWEN}"{ctx}}}}},"services":{{{svc}}}}}"#
    ))
    .unwrap()
}

#[test]
fn reqs_json_parses_task1_output() {
    let r = reqs(
        "a",
        r#","min_context":8192,"extra":1"#,
        r#""pero":{"concurrency":4}"#,
    );
    assert_eq!(r.models["vllm"].min_context, Some(8192));
    assert_eq!(r.services["pero"].concurrency, 4);
    assert!(matches!(
        RecipeReqs::from_json("{"),
        Err(DeriveError::BadRequirementsJson(_))
    ));
}

#[test]
fn a_second_models_key_derives_its_own_vllm_deployment() {
    let cat = Catalogue::from_yaml(&format!(
        "vllm:\n  {QWEN}:\n    image: \"vllm/vllm-openai:v1@{D}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: 0.5}}]\n    replicas: 1\n  org/reader:\n    image: \"vllm/vllm-openai:v1@{D}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: 0.25}}]\n    replicas: 1\n"
    ))
    .unwrap();
    let r = RecipeReqs::from_json(&format!(
        r#"{{"recipe":"a","models":{{"vllm":{{"model":"{QWEN}"}},"reader":{{"model":"org/reader","kind":"openai-chat"}}}},"services":{{}}}}"#
    ))
    .unwrap();
    let w = derive(&[r], &cat, &fleet("")).unwrap();
    let names: Vec<&str> = w.iter().map(|x| x.name.as_ref() as &str).collect();
    assert_eq!(
        names,
        ["vllm-org-reader-0", "vllm-qwen-qwen3-vl-8b-instruct-0"]
    );
    assert!(w.iter().all(|x| x.service == ServiceKind::Vllm));
}

#[test]
fn same_vllm_model_from_two_recipes_is_one_deployment_with_largest_context() {
    // The catalogue asks for two replicas; the recipes must not multiply them.
    let cat = Catalogue::from_yaml(&format!(
        "vllm:\n  {QWEN}:\n    image: \"vllm/vllm-openai:v1@{D}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: 0.5}}]\n    replicas: 2\n"
    ))
    .unwrap();
    let rs = [
        reqs("a", r#","min_context":8192"#, ""),
        reqs("b", r#","min_context":32768"#, ""),
        reqs("c", "", ""),
    ];
    let w = derive(&rs, &cat, &fleet("")).unwrap();
    assert_eq!(w.len(), 2);
    assert!(w.iter().all(|x| x.min_context == Some(32768)));
    assert_eq!(w[1].name.as_ref(), "vllm-qwen-qwen3-vl-8b-instruct-1");
}

#[test]
fn names_are_stable_and_valid() {
    let cat = real_catalogue();
    let w = derive(
        &[reqs("a", "", r#""pero":{"concurrency":1}"#)],
        &cat,
        &fleet(""),
    )
    .unwrap();
    let names: Vec<_> = w.iter().map(|x| x.name.to_string()).collect();
    assert_eq!(
        names,
        [
            "pero-0",
            "pero-1",
            "pero-2",
            "vllm-qwen-qwen3-vl-8b-instruct-0"
        ]
    );
    let long = ModelId::try_new(format!("org/{}", "x".repeat(100))).unwrap();
    let n = deployment_name(&ServiceKind::Vllm, Some(&long), 12).unwrap();
    assert_eq!(n.as_ref().len(), 63);
    assert!(n.as_ref().ends_with("-12"));
}

#[test]
fn live_recipe_makes_always_on_others_on_demand_30() {
    let cat = real_catalogue();
    let rs = [
        reqs("a", "", ""),
        RecipeReqs::from_json(
            r#"{"recipe":"b","models":{},"services":{"layout":{"concurrency":1}}}"#,
        )
        .unwrap(),
    ];
    let w = derive(&rs, &cat, &fleet("live_recipes: [b]\n")).unwrap();
    let p = |n: &str| {
        w.iter()
            .find(|x| x.name.as_ref() == n)
            .unwrap()
            .policy
            .clone()
    };
    assert_eq!(p("layout-0").kind, PolicyKind::AlwaysOn);
    assert_eq!(
        p("vllm-qwen-qwen3-vl-8b-instruct-0").kind,
        PolicyKind::OnDemand
    );
    assert_eq!(
        p("vllm-qwen-qwen3-vl-8b-instruct-0")
            .idle_stop_minutes
            .unwrap()
            .get(),
        30
    );
}

#[test]
fn fleet_override_beats_default() {
    let cat = real_catalogue();
    let f = fleet(&format!(
        "policies:\n  - {{service: vllm, policy: always_on}}\n  - {{service: vllm, model: {QWEN}, policy: on_demand}}\n  - {{service: layout, policy: always_on}}\n"
    ));
    let rs = [reqs("a", "", r#""layout":{"concurrency":1}"#)];
    let w = derive(&rs, &cat, &f).unwrap();
    let k = |n: &str| w.iter().find(|x| x.name.as_ref() == n).unwrap().policy.kind;
    assert_eq!(k("vllm-qwen-qwen3-vl-8b-instruct-0"), PolicyKind::OnDemand);
    assert_eq!(k("layout-0"), PolicyKind::AlwaysOn);
}

#[test]
fn unknown_model_names_the_model() {
    let cat = Catalogue::from_yaml("{}").unwrap();
    let e = derive(&[reqs("a", "", "")], &cat, &fleet("")).unwrap_err();
    assert!(
        matches!(&e, DeriveError::UnknownModel(m) if m.as_ref() == QWEN),
        "{e}"
    );
    let e = derive(
        &[reqs("a", "", r#""nope":{"concurrency":1}"#)],
        &Catalogue::shipped(),
        &fleet(""),
    )
    .unwrap_err();
    assert!(matches!(e, DeriveError::UnknownService(s) if s == "nope"));
}

fn cat_with(models: &[&str]) -> Catalogue {
    let mut y = String::from("vllm:\n");
    for m in models {
        y += &format!(
            "  \"{m}\":\n    image: \"vllm/vllm-openai:v1@{D}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: 0.5}}]\n"
        );
    }
    Catalogue::from_yaml(&y).unwrap()
}

fn want(recipe: &str, model: &str) -> RecipeReqs {
    RecipeReqs::from_json(&format!(
        r#"{{"recipe":"{recipe}","models":{{"vllm":{{"model":"{model}"}}}},"services":{{}}}}"#
    ))
    .unwrap()
}

#[test]
fn model_id_without_letters_or_digits_is_an_error_not_a_panic() {
    let m = ModelId::try_new("///").unwrap();
    let e = deployment_name(&ServiceKind::Vllm, Some(&m), 0).unwrap_err();
    assert!(matches!(e, DeriveError::BadModelId(_)));
    let e = derive(&[want("a", "///")], &cat_with(&["///"]), &fleet("")).unwrap_err();
    assert!(matches!(e, DeriveError::BadModelId(_)));
}

#[test]
fn two_long_ids_sharing_a_truncated_slug_collide() {
    let (a, b) = (
        format!("org/{}a", "x".repeat(100)),
        format!("org/{}b", "x".repeat(100)),
    );
    let e = derive(
        &[want("r", &a), want("r", &b)],
        &cat_with(&[&a, &b]),
        &fleet(""),
    )
    .unwrap_err();
    assert!(matches!(e, DeriveError::NameCollision(..)), "{e}");
}

#[test]
fn some_and_none_min_context_mix_takes_the_largest_some() {
    let cat = cat_with(&[QWEN]);
    let ctx = |r, c| reqs(r, c, "");
    for rs in [
        [ctx("a", ""), ctx("b", r#","min_context":4096"#)],
        [ctx("b", r#","min_context":4096"#), ctx("a", "")],
    ] {
        let w = derive(&rs, &cat, &fleet("")).unwrap();
        assert_eq!(w[0].min_context, Some(4096));
    }
}

#[test]
fn an_all_zero_digest_is_refused_when_deriving_and_names_the_entry() {
    let z = "0".repeat(64);
    let cat = Catalogue::shipped().overlay(
        Catalogue::from_yaml(&format!(
            "services:\n  kraken:\n    image: \"r/k@sha256:{z}\"\n    gpu_memory_mib: 0\nvllm:\n  m/z:\n    image: \"v/v@sha256:{z}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: 0.5}}]\n"
        ))
        .unwrap(),
    );
    let svc = RecipeReqs::from_json(
        r#"{"recipe":"a","models":{},"services":{"kraken":{"concurrency":1}}}"#,
    )
    .unwrap();
    let e = derive(&[svc], &cat, &fleet("")).unwrap_err();
    assert!(
        matches!(&e, DeriveError::PlaceholderImage(n) if n == "kraken"),
        "{e}"
    );
    let e = derive(&[want("a", "m/z")], &cat, &fleet("")).unwrap_err();
    assert!(
        e.to_string().contains("m/z") && e.to_string().contains("placeholder"),
        "{e}"
    );
}

const LAYOUT_DIGEST: &str =
    "sha256:a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";
const PERO_DIGEST: &str = "sha256:d3ad1cc23f87f03ee487b99e9585059f910609a258f8ab22388534af929bb884";

fn pero_req() -> RecipeReqs {
    RecipeReqs::from_json(r#"{"recipe":"a","models":{},"services":{"pero":{"concurrency":1}}}"#)
        .unwrap()
}

#[test]
fn derivation_refuses_a_placeholder_registry_image() {
    let e = derive(&[pero_req()], &Catalogue::shipped(), &fleet("")).unwrap_err();
    assert!(
        matches!(&e, DeriveError::PlaceholderImage(n) if n == "pero"),
        "{e}"
    );
    assert!(e.to_string().contains("overlay"), "{e}");
}

#[test]
fn overlay_with_the_real_host_derives() {
    let over = Catalogue::from_layers(&[format!(
        "services:\n  pero:\n    image: \"reg.test/archaic/deploy-pero@{PERO_DIGEST}\"\n"
    )])
    .unwrap();
    let w = derive(&[pero_req()], &over, &fleet("")).unwrap();
    assert!(w[0].image.as_ref().starts_with("reg.test/"), "{:?}", w[0]);
}

/// The shipped catalogue with the real registry set, as a private overlay does.
fn real_catalogue() -> Catalogue {
    Catalogue::from_layers(&[format!(
        "services:\n  layout:\n    image: \"reg.test/archaic/deploy-layout@{LAYOUT_DIGEST}\"\n  pero:\n    image: \"reg.test/archaic/deploy-pero@{PERO_DIGEST}\"\n"
    )])
    .unwrap()
}

/// A service that this program has never heard of: the catalogue says what it is.
#[test]
fn a_service_is_deployed_by_its_name() {
    let mut cat = real_catalogue();
    cat.services.extend(
        Catalogue::from_yaml(&format!(
            "services:\n  scale-9-9-9:\n    image: \"reg.test/archaic/scale@{LAYOUT_DIGEST}\"\n    gpu_memory_mib: 0\n    replicas: 2\n"
        ))
        .unwrap()
        .services,
    );
    let r = RecipeReqs::from_json(
        r#"{"recipe":"a","models":{},"services":{"scale-9-9-9":{"concurrency":1}}}"#,
    )
    .unwrap();
    let all = derive(std::slice::from_ref(&r), &cat, &fleet("")).unwrap();
    let names: Vec<&str> = all.iter().map(|w| w.name.as_ref()).collect();
    assert_eq!(names, ["scale-9-9-9-0", "scale-9-9-9-1"]);
    let f = fleet("pins:\n  - {service: scale-9-9-9, host: gpu1, replica: 1, port: 8400}\n");
    let mut placed = place(
        &derive(std::slice::from_ref(&r), &cat, &f).unwrap(),
        &f,
        &[],
    )
    .unwrap();
    let d = placed.deployments.remove(1);
    assert_eq!(d.placement.port, Port::try_new(8400).unwrap());
    // on the wire and in files it is the plain name, as those that are known
    let v = serde_json::to_value(&d).unwrap();
    assert_eq!(v["service"], "scale-9-9-9");
    assert_eq!(serde_json::from_value::<Deployment>(v).unwrap(), d);
    // one that nobody describes, and a slip in the hosts file
    let e = derive(&[r], &real_catalogue(), &fleet("")).unwrap_err();
    assert!(
        matches!(&e, DeriveError::UnknownService(s) if s == "scale-9-9-9"),
        "{e}"
    );
    let e = derive(
        &[],
        &cat,
        &fleet("pins:\n  - {service: perro, host: gpu1}\n"),
    )
    .unwrap_err();
    assert!(
        matches!(&e, DeriveError::UnknownService(s) if s == "perro"),
        "{e}"
    );
    let policy = "policies:\n  - {service: perro, policy: always_on}\n";
    assert!(derive(&[], &cat, &fleet(policy)).is_err());
}

#[test]
fn a_services_name_has_one_form() {
    // the known ones are themselves, and never a name
    for (n, k) in [
        ("vllm", ServiceKind::Vllm),
        ("pero", ServiceKind::Pero),
        ("gridsep", ServiceKind::Gridsep),
    ] {
        assert_eq!(n.parse::<ServiceKind>().unwrap(), k);
        assert_eq!(serde_json::to_value(&k).unwrap(), n);
        assert!(ServiceName::try_new(n).is_err());
    }
    let longest = "a".repeat(MAX_SERVICE_NAME);
    for n in ["lines", "glue-scale-9-9-9", "a", longest.as_str()] {
        let k: ServiceKind = n.parse().unwrap();
        assert_eq!((k.as_str(), k.to_string()), (n, n.to_owned()));
        // with any number of replicas it is a deployment's name, and none of vLLM's
        assert!(deployment_name(&k, None, 9999).is_ok());
    }
    let long = "a".repeat(MAX_SERVICE_NAME + 1);
    for n in [
        "",
        "Lines",
        "9lines",
        "-a",
        "a-",
        "a--b",
        "a_b",
        "a/b",
        "a b",
        "a\nb",
        "é",
        "vllm-org-a",
        long.as_str(),
    ] {
        assert!(n.parse::<ServiceKind>().is_err(), "{n:?}");
    }
    // what is said of it holds no control characters, and not all of it
    let e = format!("a\u{1b}[31m{long}{long}")
        .parse::<ServiceKind>()
        .unwrap_err();
    assert!(!e.0.contains('\u{1b}') && e.0.len() == 80, "{e:?}");
}

#[test]
fn a_slip_in_a_name_is_said_with_the_nearest_known_one() {
    for (slip, known) in [
        ("perro", "pero"),
        ("peor", "pero"),
        ("tater", "tatr"),
        ("krakn", "kraken"),
    ] {
        assert_eq!(near(slip), Some(known), "{slip}");
        let e = DeriveError::UnknownService(slip.into()).to_string();
        assert!(e.ends_with(&format!("did you mean {known}?")), "{e}");
    }
    for own in ["lines", "glue-scale-9-9-9", "pero", "x"] {
        assert_eq!(near(own), None, "{own}");
    }
    let file = |s: &str| {
        let d = serde_json::json!({"hosts": {"h": {"kind": "local"}}, "deployments": [{
            "name": "a", "service": s, "image": "reg.test/x:1", "settings": {"gpu_memory_mib": 0},
            "placement": {"host": "h", "gpu": 0, "port": 8300, "bind": "127.0.0.1"}, "policy": "always_on"}]});
        DeploymentsFile::from_yaml(&d.to_string()).unwrap().slips()
    };
    assert!(
        matches!(&file("perro")[..], [w] if w.contains("was pero meant?")),
        "{:?}",
        file("perro")
    );
    assert!(file("lines").is_empty() && file("pero").is_empty());
}

/// 58 characters, a dash and five digits are one too many.
#[test]
fn a_name_that_gets_too_long_is_an_error() {
    let s: ServiceKind = "a".repeat(MAX_SERVICE_NAME).parse().unwrap();
    assert!(deployment_name(&s, None, 9999).is_ok());
    let e = deployment_name(&s, None, 10_000).unwrap_err();
    assert!(matches!(e, DeriveError::NameTooLong(_)), "{e}");
}

/// A recipe whose model nobody has put into the catalogue: the others are served, and what this one needs does not look unneeded.
#[test]
fn a_recipe_that_cannot_be_served_stops_no_other() {
    let cat = real_catalogue();
    let lost = RecipeReqs::from_json(
        r#"{"recipe":"lost","models":{"vllm":{"model":"org/None.1"}},"services":{"layout":{"concurrency":1},"lines":{"concurrency":1}}}"#,
    )
    .unwrap();
    let f = fleet("");
    let (wanted, refused) = derive_each(&[lost.clone(), pero_req()], &cat, &f, &|_| false).unwrap();
    assert!(wanted.iter().all(|w| w.service == ServiceKind::Pero) && !wanted.is_empty());
    let [r] = &refused[..] else {
        panic!("{refused:?}")
    };
    assert_eq!(r.recipe, "lost");
    assert!(
        r.why.contains("org/None.1 is not in the catalogue"),
        "{}",
        r.why
    );
    let needs = |n: &str| r.needs(&DeploymentName::try_new(n).unwrap());
    for n in [
        "vllm-org-none-1-0",
        "vllm-org-none-1-7",
        "layout-0",
        "lines-3",
    ] {
        assert!(needs(n), "{n}");
    }
    for n in [
        "vllm-org-none-0",
        "vllm-org-none-1",
        "layout",
        "layout-x-0",
        "pero-0",
        "lines-00",
    ] {
        assert!(!needs(n), "{n}");
    }
    // what runs and only the refused one needs is wanted still; what does not run is not started for it
    let runs = |n: &DeploymentName| n.as_ref() == "layout-0";
    let (wanted, _) = derive_each(&[lost.clone(), pero_req()], &cat, &f, &runs).unwrap();
    let names: Vec<&str> = wanted.iter().map(|w| w.name.as_ref()).collect();
    assert!(names.contains(&"layout-0"), "{names:?}");
    assert!(!names.iter().any(|n| n.starts_with("lines")), "{names:?}");
    // the hosts file is not one recipe's fault
    let bad = fleet("pins:\n  - {service: perro, host: gpu1}\n");
    assert!(derive_each(&[pero_req()], &cat, &bad, &|_| false).is_err());
    // with all of them good it says what `derive` says
    let (w, none) = derive_each(&[pero_req()], &cat, &f, &|_| false).unwrap();
    assert_eq!(
        (w, none),
        (derive(&[pero_req()], &cat, &f).unwrap(), vec![])
    );
}

/// `main` serves live and is refused for a service that is missing; `small` wants less of the same model. What `main` needs of it still
/// counts, or the model would get a small context and could fall asleep because of a mistake that has nothing to do with it.
#[test]
fn a_refused_recipe_still_says_how_much_it_needs() {
    let cat = real_catalogue();
    let model = cat.vllm.keys().next().unwrap().clone();
    let recipe = |name: &str, context: u64, services: serde_json::Value| {
        let r = serde_json::json!({"recipe": name, "services": services,
            "models": {"vllm": {"model": model, "min_context": context}}});
        RecipeReqs::from_json(&r.to_string()).unwrap()
    };
    let main = recipe(
        "main",
        32768,
        serde_json::json!({"nowhere": {"concurrency": 1}}),
    );
    let small = recipe("small", 2048, serde_json::json!({}));
    let f = fleet("live_recipes: [main]\n");
    let (wanted, refused) = derive_each(&[main, small], &cat, &f, &|_| false).unwrap();
    assert_eq!(refused.len(), 1);
    assert!(!wanted.is_empty());
    for w in &wanted {
        assert_eq!(w.min_context, Some(32768));
        assert_eq!(w.policy.kind, PolicyKind::AlwaysOn);
    }
}

/// Two model ids that give one name: alone the refused recipe's part is fine, beside the others it is not. They keep their plan.
#[test]
fn a_part_of_a_refused_recipe_that_does_not_go_with_the_others_is_left_out() {
    let entry = format!(
        "{{image: \"reg.test/v@{D}\", default_max_model_len: 4096, fractions: [{{min_card_mib: 0, fraction: 0.4}}]}}"
    );
    let cat =
        Catalogue::from_yaml(&format!("vllm:\n  org/a.1: {entry}\n  org/a-1: {entry}\n")).unwrap();
    let ask = |recipe: &str, model: &str, more: &str| {
        let r = format!(
            r#"{{"recipe":"{recipe}","models":{{"vllm":{{"model":"{model}"}}}},"services":{{{more}}}}}"#
        );
        RecipeReqs::from_json(&r).unwrap()
    };
    let good = ask("good", "org/a.1", "");
    let lost = ask("lost", "org/a-1", r#""nowhere":{"concurrency":1}"#);
    let (wanted, refused) = derive_each(&[good, lost], &cat, &fleet(""), &|_| true).unwrap();
    assert_eq!(refused.len(), 1);
    let models: Vec<_> = wanted
        .iter()
        .map(|w| w.model.as_ref().unwrap().to_string())
        .collect();
    assert_eq!(models, ["org/a.1"]);
}
