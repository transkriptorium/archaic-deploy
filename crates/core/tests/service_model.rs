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
    // a need that names no model takes any of them, as before
    let any = Need {
        model: None,
        ..ask("m@1")
    };
    assert!(matches(&any, &d[0]).is_ok() && matches(&any, &d[1]).is_ok());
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
