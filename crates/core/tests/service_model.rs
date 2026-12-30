//! A service of its own that runs one exact model: the files that go with it, the deployment that names it, where it is mounted.

use archaic_deploy_core::*;
use serde_json::json;

const Z: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const IMAGE: &str = "r/h@sha256:1111111111111111111111111111111111111111111111111111111111111111";
const A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn cat(model: &str) -> Catalogue {
    assert_ne!(Z, "");
    Catalogue::from_yaml(&format!(
        "services:\n  splitter:\n    image: \"{IMAGE}\"\n    gpu_memory_mib: 0\n{model}"
    ))
    .unwrap()
}

const SLOT: &str = "    model:\n      tasks: [splitting]\n      formats: [torch]\n      path: /model\n      args: [\"--model\", \"{path}\"]\n      env: {WEIGHTS: \"{path}\"}\n      files: [\"*.ckpt\", config.yaml]\n";

fn fleet(root: &str) -> FleetFile {
    FleetFile::from_yaml(&format!(
        "fleet: f\nhosts:\n  n1:\n    kind: node\n    gpus: []\n    bind: 127.0.0.1\n    ports: {{from: 8300, to: 8310}}\n    mount_roots: []\n{root}"
    ))
    .unwrap()
}

fn need(recipe: &str, wants: &[(&str, &str)]) -> RecipeReqs {
    let wants: serde_json::Map<_, _> = wants
        .iter()
        .enumerate()
        .map(|(i, (model, digest))| {
            (
                format!("k{i}"),
                json!({"service": "splitter", "model": model, "digest": digest}),
            )
        })
        .collect();
    serde_json::from_value(json!({"recipe": recipe, "service_models": wants})).unwrap()
}

fn run(reqs: &[RecipeReqs], c: &Catalogue, f: &FleetFile) -> Result<Vec<Deployment>, String> {
    derive_placed_each(reqs, c, f, &[])
        .map(|(_, placed, ..)| placed.deployments)
        .map_err(|e| e.to_string())
}

fn names(d: &[Deployment]) -> Vec<String> {
    d.iter().map(|d| d.name.to_string()).collect()
}

#[test]
fn a_deployment_names_its_model_and_mounts_exactly_its_files_read_only() {
    let f = fleet("    model_root: /srv/weights\n");
    let d = run(&[need("r", &[("lines-mlp@3", A)])], &cat(SLOT), &f).unwrap();
    assert_eq!(names(&d), ["splitter-lines-mlp-3-0"]);
    let Settings::Service(s) = &d[0].settings else {
        panic!("{:?}", d[0].settings)
    };
    assert_eq!(s.model.as_ref().unwrap().to_string(), "lines-mlp@3");
    assert_eq!(s.args, ["--model", "/model"]);
    assert_eq!(s.env["WEIGHTS"], "/model");
    let m = s.mounts.last().unwrap();
    assert_eq!(m.host_path, format!("/srv/weights/sha256-{}", &A[7..]));
    assert_eq!((m.container_path.as_str(), m.read_only), ("/model", true));
}

#[test]
fn two_versions_are_two_deployments_and_one_version_asked_twice_is_one() {
    let f = fleet("    model_root: /srv/weights\n");
    let both = [
        need("r1", &[("m@1", A), ("m@2", B)]),
        need("r2", &[("m@1", A)]),
    ];
    let d = run(&both, &cat(SLOT), &f).unwrap();
    assert_eq!(names(&d), ["splitter-m-1-0", "splitter-m-2-0"]);
    // the same version cannot be two sets of files
    let e = run(
        &[need("r1", &[("m@1", A)]), need("r2", &[("m@1", B)])],
        &cat(SLOT),
        &f,
    )
    .unwrap_err();
    assert!(e.contains("more than one set of files"), "{e}");
}

#[test]
fn a_service_that_says_nothing_of_models_is_not_asked_for_one() {
    let f = fleet("    model_root: /srv/weights\n");
    let e = derive(&[need("r", &[("m@1", A)])], &cat(""), &f).unwrap_err();
    assert!(e.to_string().contains("says nothing of the models"), "{e}");
    // in a plan the recipe is refused with that reason, and the others go on
    let (_, _, refused, _) =
        derive_placed_each(&[need("r", &[("m@1", A)])], &cat(""), &f, &[]).unwrap();
    assert!(refused[0].why.contains("says nothing of the models"));
}

#[test]
fn a_machine_without_a_folder_for_models_gets_none() {
    let e = run(&[need("r", &[("m@1", A)])], &cat(SLOT), &fleet("")).unwrap_err();
    assert!(e.contains("model_root"), "{e}");
}

#[test]
fn a_need_with_a_model_is_met_by_that_deployment_alone() {
    let f = fleet("    model_root: /srv/weights\n");
    let d = run(&[need("r", &[("m@1", A), ("m@2", B)])], &cat(SLOT), &f).unwrap();
    let ask = |m: &str| Need {
        service: "splitter".parse().unwrap(),
        model: Some(ModelId::try_new(m).unwrap()),
        min_context: None,
    };
    assert!(matches(&ask("m@1"), &d[0]).is_ok());
    assert!(
        matches(&ask("m@2"), &d[0])
            .unwrap_err()
            .contains("model is m@1")
    );
    assert!(matches(&ask("m@2"), &d[1]).is_ok());
    // a need that names no model is never met by one that runs a model: its step must not reach what another step chose
    let none = Need {
        model: None,
        ..ask("m@1")
    };
    for d in &d {
        assert!(matches(&none, d).unwrap_err().contains("none is asked for"));
    }
}

#[test]
fn files_written_before_this_still_read() {
    let r = RecipeReqs::from_json(r#"{"recipe":"a","models":{},"services":{}}"#).unwrap();
    assert!(r.service_models.is_empty());
    assert!(cat("").services.values().all(|e| e.model.is_none()));
    let f = fleet("");
    assert!(f.hosts.values().all(|h| h.model_root.is_none()));
}

fn file(path: &str, size: u64) -> ModelFile {
    ModelFile {
        path: path.into(),
        size,
        sha256: None,
    }
}

/// What MLflow lists for a logged model: the weights and its settings beside code, a pickled program and environment files.
#[test]
fn only_the_files_a_service_takes_are_chosen() {
    let all: Vec<ModelFile> = [
        "MLmodel",
        "conda.yaml",
        "python_env.yaml",
        "requirements.txt",
        "python_model.pkl",
        "code/lines.py",
        "model.ckpt",
        "config.yaml",
        "data/other.ckpt",
        "model.ckpt.bak",
    ]
    .map(|p| file(p, 1))
    .into();
    let take = |p: &[&str]| -> Vec<String> {
        let p: Vec<String> = p.iter().map(|s| s.to_string()).collect();
        select_files(&all, &p).into_iter().map(|f| f.path).collect()
    };
    assert_eq!(
        take(&["*.ckpt", "config.yaml"]),
        ["model.ckpt", "config.yaml"]
    );
    // `*` stays within one name; a folder is named
    assert_eq!(take(&["data/*.ckpt"]), ["data/other.ckpt"]);
    // no patterns: all of them, as a service did before it said which
    assert_eq!(take(&[]).len(), all.len());
}

#[test]
fn what_an_image_says_of_the_files_it_takes_is_checked() {
    let label = |files: &str| {
        format!(
            r#"{{"schema":1,"name":"splitter","version":"1","memory":{{"cpu":{{"ram_mib":200}}}},
            "model":{{"tasks":["splitting"],"formats":["torch"],"path":"/model","files":{files}}}}}"#
        )
    };
    let ok = ServiceDescription::from_label(&label(r#"["*.ckpt","config.yaml"]"#)).unwrap();
    assert_eq!(ok.model.unwrap().files, ["*.ckpt", "config.yaml"]);
    for bad in [
        r#"["../x"]"#,
        r#"["/etc/x"]"#,
        r#"["a**b"]"#,
        r#"[""]"#,
        r#"["a b"]"#,
    ] {
        let e = ServiceDescription::from_label(&label(bad)).unwrap_err();
        assert_eq!(e.field, "model.files", "{bad}");
    }
    // an image that does not say takes all
    let none = ServiceDescription::from_label(&label("[]")).unwrap();
    assert!(none.model.unwrap().files.is_empty());
}

fn name_of(service: &str, model: &str) -> String {
    let s: ServiceKind = service.parse().unwrap();
    deployment_name(&s, Some(&ModelId::try_new(model).unwrap()), 0)
        .unwrap()
        .to_string()
}

#[test]
fn a_long_name_is_cut_and_its_version_is_not() {
    let (a, b) = (
        format!("{}a", "x".repeat(59)),
        format!("{}b", "x".repeat(59)),
    );
    let all: Vec<String> = [&a, &b]
        .iter()
        .flat_map(|n| ["1", "12"].map(|v| name_of("splitter", &format!("{n}@{v}"))))
        .collect();
    for n in &all {
        assert!(n.len() <= 63, "{n}");
    }
    // two names with one beginning, two versions each: four deployments
    let mut sorted = all.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 4, "{all:?}");
    // the version stands in the name, before its hash and the replica
    assert!(all[0].contains("-1-") && all[1].contains("-12-"), "{all:?}");
    // a name of 57 letters is the case of two versions that were one name
    let n = "y".repeat(57);
    assert_ne!(
        name_of("splitter", &format!("{n}@1")),
        name_of("splitter", &format!("{n}@2"))
    );
    // the same asked again is the same
    assert_eq!(
        name_of("splitter", &format!("{n}@1")),
        name_of("splitter", &format!("{n}@1"))
    );
    // a name that fits is plain
    assert_eq!(name_of("splitter", "lines-mlp@3"), "splitter-lines-mlp-3-0");
}

/// A changed name restarts a model: vLLM's are what they were.
#[test]
fn the_names_of_vllm_deployments_are_unchanged() {
    assert_eq!(
        name_of("vllm", "Qwen/Qwen3-VL-8B-Instruct"),
        "vllm-qwen-qwen3-vl-8b-instruct-0"
    );
    assert_eq!(name_of("vllm", "org/model@abc"), "vllm-org-model-abc-0");
    let long = format!("org/{}", "x".repeat(100));
    assert_eq!(
        name_of("vllm", &long),
        format!("vllm-org-{}-0", "x".repeat(52))
    );
}

/// A logged model as MLflow holds it: the weights and their settings under `artifacts/`, beside the program and the environment.
const LOGGED: [&str; 9] = [
    "MLmodel",
    "conda.yaml",
    "python_env.yaml",
    "requirements.txt",
    "python_model.pkl",
    "code/lines.py",
    "artifacts/model.ckpt",
    "artifacts/config.yaml",
    "artifacts/names.json",
];

fn taken() -> Vec<String> {
    [
        "*.ckpt",
        "config.yaml",
        "artifacts/*.ckpt",
        "artifacts/config.yaml",
    ]
    .map(String::from)
    .into()
}

#[test]
fn a_logged_model_gives_its_weights_and_settings_and_nothing_else() {
    let all: Vec<ModelFile> = LOGGED.map(|p| file(p, 1)).into();
    let got: Vec<String> = take_files("splitter", &all, &taken())
        .unwrap()
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(got, ["artifacts/model.ckpt", "artifacts/config.yaml"]);
    // a model of another form holds none of them, and the reason says so before anything is sent
    let other = [file("data/model.pth", 1), file("MLmodel", 1)];
    let e = take_files("splitter", &other, &taken()).unwrap_err();
    assert_eq!(
        e.0,
        "this model holds none of the files that splitter takes"
    );
}

#[test]
fn a_model_whose_files_are_known_to_hold_none_that_a_service_takes_does_not_fit() {
    let serves: ServesModels = serde_json::from_value(json!({
        "tasks": ["t"], "formats": ["torch"], "path": "/model", "files": taken()
    }))
    .unwrap();
    let say = |v: &str| {
        Some(Fact {
            value: v.into(),
            from: Said::Tag,
        })
    };
    let mut facts = ModelFacts {
        task: say("t"),
        format: say("torch"),
        ..Default::default()
    };
    // not listed: nothing to say
    assert_eq!(fits(&serves, &facts), Ok(()));
    facts.files = Some(LOGGED.map(String::from).into());
    assert_eq!(fits(&serves, &facts), Ok(()));
    facts.files = Some(vec!["data/model.pth".into(), "MLmodel".into()]);
    let e = fits(&serves, &facts).unwrap_err();
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].code, Misfits::Files);
    assert_eq!(e[0].wants, taken());
    // a service that does not say which files it takes asks for none
    let any: ServesModels =
        serde_json::from_value(json!({"tasks": ["t"], "formats": ["torch"], "path": "/m"}))
            .unwrap();
    assert_eq!(fits(&any, &facts), Ok(()));
}

#[test]
fn a_refused_recipe_keeps_the_model_that_runs_for_it() {
    let f = fleet("    model_root: /srv/weights\n");
    // one recipe asks for a model that runs and for a service that this catalogue does not have
    let mut r = need("r", &[("m@1", A)]);
    r.services
        .insert("nowhere".into(), ServiceReq { concurrency: 1 });
    let c = cat(SLOT);
    let runs = |n: &DeploymentName| n.as_ref() == "splitter-m-1-0";
    let (wanted, refused) = derive_each(&[r], &c, &f, &runs).unwrap();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].service_models.len(), 1);
    // what runs for it stays wanted, as it would for a model of vllm
    assert_eq!(
        wanted
            .iter()
            .map(|w| w.name.to_string())
            .collect::<Vec<_>>(),
        ["splitter-m-1-0"]
    );
    // and is known as what the refused recipe needs
    let name = DeploymentName::try_new("splitter-m-1-0").unwrap();
    assert!(refused[0].needs(&name));
    // one that nothing runs is not started for a refused recipe
    let (wanted, _) = derive_each(&[need("r", &[("m@1", A)])], &c, &f, &|_| false).unwrap();
    assert_eq!(wanted.len(), 1);
    let mut r = need("r", &[("m@1", A)]);
    r.services
        .insert("nowhere".into(), ServiceReq { concurrency: 1 });
    let (wanted, _) = derive_each(&[r], &c, &f, &|_| false).unwrap();
    assert!(wanted.is_empty());
}

/// What a node was told by the version before this one has no `model`: it is still met by a need that names none, and by none that does.
#[test]
fn a_deployment_told_before_models_existed_still_serves_a_need_without_a_model() {
    let told = json!({
        "name": "layout-0", "service": "layout", "image": IMAGE,
        "settings": {"gpu_memory_mib": 2000, "args": [], "env": {}, "mounts": []},
        "placement": {"host": "n1", "gpu": 0, "port": 8300, "bind": "127.0.0.1"},
        "policy": "always_on"
    });
    let d: Deployment = serde_json::from_value(told).unwrap();
    let Settings::Service(s) = &d.settings else {
        panic!("{:?}", d.settings)
    };
    assert!(s.model.is_none());
    let plain = Need {
        service: "layout".parse().unwrap(),
        model: None,
        min_context: None,
    };
    assert_eq!(matches(&plain, &d), Ok(()));
    // and a need that names a model is not met by it, as it never was
    let named = Need {
        model: Some(ModelId::try_new("m@1").unwrap()),
        ..plain
    };
    assert!(matches(&named, &d).is_err());
    // written again it is the same, with no `model` in it
    let again = serde_json::to_value(&d).unwrap();
    assert!(
        again["settings"].get("model").is_none_or(|m| m.is_null()),
        "{again}"
    );
}

/// A service that was handed a model of a source reports its own name for the files, never the id the catalogue calls it by: it is ready all the same.
#[test]
fn a_service_with_a_model_of_a_source_is_ready_though_it_reports_its_files_name() {
    let f = fleet("    model_root: /srv/weights\n");
    let health = |name: &str| Observed {
        health: Some(HealthReport {
            ok: true,
            model: Some(name.into()),
        }),
        models: None,
    };
    let d = run(&[need("r", &[("mlflow:lines-mlp@3", A)])], &cat(SLOT), &f).unwrap();
    assert_eq!(
        evaluate(&Expect::of(&d[0]), &health("geom_Mlp-v3.ckpt")),
        Readiness::Ready
    );
    // one named by an id that a service does say, as before, is held to it
    let d = run(&[need("r", &[("lines-mlp@3", A)])], &cat(SLOT), &f).unwrap();
    assert!(matches!(
        evaluate(&Expect::of(&d[0]), &health("geom_Mlp-v3.ckpt")),
        Readiness::Mismatch(_)
    ));
    assert_eq!(
        evaluate(&Expect::of(&d[0]), &health("lines-mlp@3")),
        Readiness::Ready
    );
}
