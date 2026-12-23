//! What runs code that people write runs closed, or not at all.
use archaic_deploy_core::*;
use serde_json::{Value, json};

const DIGEST: &str = "a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";

fn file(host: &str, repo: &str, settings: Value) -> Result<Deployment, String> {
    let hosts = match host {
        "agent" => {
            json!({"h": {"kind": "agent", "url": "http://10.0.0.2:1", "key_env": "ARCHAIC_DEPLOY_KEY_H"}})
        }
        kind => json!({"h": {"kind": kind}}),
    };
    let bind = if host == "agent" {
        "10.0.0.2"
    } else {
        "127.0.0.1"
    };
    let file = json!({"hosts": hosts, "deployments": [{
        "name": "x", "service": "kraken",
        "image": format!("reg.test/archaic/{repo}@sha256:{DIGEST}"),
        "settings": settings,
        "placement": {"host": "h", "gpu": 0, "port": 8300, "bind": bind},
        "policy": "always_on",
    }]});
    DeploymentsFile::from_yaml(&file.to_string())
        .map(|mut f| f.deployments.remove(0))
        .map_err(|e| e.to_string())
}

fn function() -> Value {
    json!({"gpu_memory_mib": 0, "closed": "function"})
}

fn builder() -> Value {
    json!({"gpu_memory_mib": 0, "closed": "builder", "mounts": [{"host_path": "/srv/keys/receipt", "container_path": "/run/secrets/receipt"}]})
}

fn with(mut v: Value, key: &str, to: Value) -> Value {
    v[key] = to;
    v
}

#[test]
fn a_plan_with_a_glue_image_and_without_walls_is_refused() {
    for repo in ["glue-reading-vote", "glue-builder", "glue-publisher"] {
        let e = file("node", repo, json!({"gpu_memory_mib": 0})).unwrap_err();
        assert!(e.contains("closed"), "{repo}: {e}");
    }
    assert!(file("node", "glue-reading-vote", function()).is_ok());
    assert!(file("node", "glue-builder", builder()).is_ok());
}

#[test]
fn a_function_brings_nothing_of_its_own() {
    let images = json!({"GLUE_IMAGES_FROM": "https://gateway.example/"});
    let picture = json!({"gpu_memory_mib": 0, "closed": "image_function", "env": images});
    assert!(file("node", "glue-crop", picture.clone()).is_ok());
    let key = json!([{"host_path": "/srv/keys/receipt", "container_path": "/run/secrets/receipt"}]);
    let env = json!({"LD_PRELOAD": "x"});
    for (what, repo, bad) in [
        (
            "a mount",
            "glue-crop",
            with(function(), "mounts", key.clone()),
        ),
        (
            "an argument",
            "glue-crop",
            with(function(), "args", json!(["--x"])),
        ),
        (
            "a variable",
            "glue-crop",
            with(function(), "env", env.clone()),
        ),
        (
            "the images' address",
            "glue-crop",
            with(function(), "env", images),
        ),
        (
            "another variable",
            "glue-crop",
            with(picture.clone(), "env", env),
        ),
        (
            "a mount beside images",
            "glue-crop",
            with(picture, "mounts", key),
        ),
        (
            "a card",
            "glue-crop",
            with(function(), "gpu_memory_mib", json!(100)),
        ),
        (
            "the walls of the builder",
            "glue-crop",
            with(function(), "closed", json!("builder")),
        ),
        ("a builder as a function", "glue-builder", function()),
        (
            "a builder without its key",
            "glue-builder",
            with(builder(), "mounts", json!([])),
        ),
        ("another image", "deploy-kraken", function()),
    ] {
        assert!(file("node", repo, bad).is_err(), "{what}");
    }
    let mut open = builder();
    open["mounts"][0]["read_only"] = false.into();
    assert!(file("node", "glue-builder", open).is_err());
    let mut elsewhere = builder();
    elsewhere["mounts"][0]["container_path"] = "/etc".into();
    assert!(file("node", "glue-builder", elsewhere).is_err());
}

#[test]
fn an_agent_has_no_network_without_a_way_out() {
    let e = file("agent", "glue-reading-vote", function()).unwrap_err();
    assert!(e.contains("node"), "{e}");
}

/// The numbers the engine's own test runs with (`images/tests/glue.sh` in archaic-recipes).
#[test]
fn the_numbers() {
    let of = |c: Closed| {
        let w = c.walls();
        (w.memory_mib, w.pids, w.cpus, w.work_mib, w.way_out)
    };
    assert_eq!(of(Closed::Builder), (18432, 2048, 4, Some(2048), false));
    assert_eq!(of(Closed::Publisher), (512, 128, 1, None, true));
    assert_eq!(of(Closed::Function), (2304, 256, 1, None, false));
    assert_eq!(of(Closed::ImageFunction), (4736, 256, 2, None, true));
}

#[test]
fn a_closed_container_has_no_card_and_a_user_of_its_own() {
    let mut d = file("node", "glue-reading-vote", function()).unwrap();
    let one = container_spec(&d, None).unwrap();
    // the machine has cards, and it gets none
    assert!(!d.placement.cpu_only && one.cpu_only);
    assert_eq!(one.user(), Some(2_000_008_300));
    d.placement.port = Port::try_new(8301).unwrap();
    assert_eq!(
        container_spec(&d, None).unwrap().user(),
        Some(2_000_008_301)
    );
}

/// Written down before `closed` existed: a new field must not replace every container there is.
#[test]
fn an_open_service_keeps_its_hash() {
    let d = file("node", "deploy-kraken", json!({"gpu_memory_mib": 0})).unwrap();
    let s = container_spec(&d, None).unwrap();
    assert_eq!(s.user(), None);
    assert_eq!(
        s.labels[LABEL_SPEC_HASH],
        "fda1a6e06ae423ce53ac41d700d301bb61285562b826726b19959b9a406e9518"
    );
}

/// A version that did not know `closed` would start a function without walls if it dropped the word. Released ones refuse it, and so must this one refuse what comes
/// after it: in a plan, and in a catalogue.
#[test]
fn a_word_from_a_later_version_is_refused_and_not_dropped() {
    let later = with(function(), "walls", json!("higher"));
    assert!(file("node", "glue-reading-vote", later).is_err());
    let entry = |more: &str| {
        let image = format!("reg.test/archaic/glue-x@sha256:{DIGEST}");
        let yaml = format!(
            "services:\n  kraken: {{image: \"{image}\", gpu_memory_mib: 0, closed: function{more}}}\n"
        );
        Catalogue::from_yaml(&yaml)
            .map(drop)
            .map_err(|e| e.to_string())
    };
    assert_eq!(entry(""), Ok(()));
    assert!(entry(", walls: higher").unwrap_err().contains("walls"));
}

/// Its image may have any name: what is called like a function is one.
#[test]
fn what_is_called_like_a_function_runs_only_closed() {
    for (name, service) in [("x", "glue-vote"), ("glue-vote-0", "kraken")] {
        let v = json!({"hosts": {"h": {"kind": "node"}}, "deployments": [{
            "name": name, "service": service, "image": format!("reg.test/archaic/vote@sha256:{DIGEST}"),
            "settings": {"gpu_memory_mib": 0},
            "placement": {"host": "h", "gpu": 0, "port": 8300, "bind": "127.0.0.1"}, "policy": "always_on"}]});
        let v = v.to_string().replace("\"node\"", "\"local\"");
        let e = DeploymentsFile::from_yaml(&v).unwrap_err().to_string();
        assert!(e.contains("runs only `closed`"), "{name} {service}: {e}");
    }
}
