use archaic_deploy_core::{Catalogue, CatalogueError, ModelId, ServiceKind};
use std::{fs, path::PathBuf};

const D: &str = "sha256:d825baf9ce4b1b6bfc5ecc7b79880c7e6748c65a72d697ce3d47607aafa84c6e";

fn model() -> ModelId {
    ModelId::try_new("Qwen/Qwen3-VL-8B-Instruct").unwrap()
}

fn one(image: &str, fractions: &str) -> String {
    format!(
        "vllm:\n  m/x:\n    image: \"{image}\"\n    default_max_model_len: 4096\n    fractions: {fractions}\n"
    )
}

#[test]
fn shipped_catalogue_parses() {
    let c = Catalogue::shipped();
    assert!(c.vllm.contains_key(&model()));
    let s = &c.services;
    assert_eq!(s[&ServiceKind::Pero].replicas, 3);
    assert_eq!(s[&ServiceKind::Pero].gpu_memory_mib, 2500);
    assert_eq!(s[&ServiceKind::Layout].gpu_memory_mib, 3000);
    assert!(s.contains_key(&ServiceKind::Tatr));
    assert_eq!(s[&ServiceKind::Kraken].gpu_memory_mib, 0);
}

#[test]
fn unpinned_image_is_refused() {
    let e = Catalogue::from_yaml(&one(
        "vllm/vllm-openai:v0.33.0",
        "[{min_card_mib: 1, fraction: 0.5}]",
    ));
    assert!(matches!(e, Err(CatalogueError::ImageNotPinned(_))));
}

#[test]
fn empty_fractions_are_refused() {
    let e = Catalogue::from_yaml(&one(&format!("v/v@{D}"), "[]"));
    assert!(matches!(e, Err(CatalogueError::NoTiers(_))));
}

#[test]
fn overlay_replaces_one_entry_keeps_the_rest() {
    let over = Catalogue::from_yaml(&format!(
        "services:\n  pero:\n    image: \"a/b@{D}\"\n    gpu_memory_mib: 1\n    replicas: 2\n"
    ))
    .unwrap();
    let c = Catalogue::shipped().overlay(over);
    assert_eq!(c.services[&ServiceKind::Pero].replicas, 2);
    assert_eq!(c.services[&ServiceKind::Layout].gpu_memory_mib, 3000);
    assert!(c.vllm.contains_key(&model()));
}

#[test]
fn shipped_digests_match_images_lock() {
    let lock = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../images/images.lock"),
    )
    .unwrap();
    let c = Catalogue::shipped();
    let images = c
        .vllm
        .values()
        .map(|e| &e.image)
        .chain(c.services.values().map(|e| &e.image));
    for image in images {
        let (name, digest) = image.as_ref().rsplit_once('@').unwrap();
        let repo = name
            .split(':')
            .next()
            .unwrap()
            .trim_start_matches("docker.io/");
        assert!(
            lock.lines()
                .any(|l| l.contains(repo) && l.ends_with(digest)),
            "{image} is not in images.lock"
        );
    }
}

#[test]
fn unfilled_values_are_refused_and_the_message_names_the_entry() {
    let v = |field: &str, val: &str| {
        let mut e = format!(
            "vllm:\n  tuned-vl:\n    image: \"v/v@{D}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: 0.5}}]\n    max_num_seqs: 8\n    mounts: [{{host_path: /x, container_path: /y}}]\n"
        );
        e = e.replace(
            &e.lines().find(|l| l.contains(field)).unwrap().to_string(),
            &format!("    {field}: {val}"),
        );
        Catalogue::from_yaml(&e).unwrap_err().to_string()
    };
    assert!(v("default_max_model_len", "0").contains("vllm tuned-vl"));
    assert!(v("fractions", "[{min_card_mib: 1, fraction: 0}]").contains("vllm tuned-vl"));
    assert!(v("max_num_seqs", "0").contains("vllm tuned-vl"));
    assert!(v("mounts", "[{host_path: \"\", container_path: /y}]").contains("vllm tuned-vl"));
}

#[test]
fn a_later_layer_fills_what_an_earlier_one_left_empty() {
    let base = format!(
        "vllm:\n  tuned-vl:\n    image: \"v/v@{D}\"\n    default_max_model_len: 4096\n    fractions: [{{min_card_mib: 1, fraction: 0.5}}]\n    mounts: [{{host_path: \"\", container_path: /y}}]\n"
    );
    let host =
        "vllm:\n  tuned-vl:\n    mounts: [{host_path: /h, container_path: /y}]\n".to_string();
    let err = Catalogue::from_layers(std::slice::from_ref(&base))
        .unwrap_err()
        .to_string();
    assert!(err.contains("vllm tuned-vl"), "{err}");
    let cat = Catalogue::from_layers(&[base, host]).unwrap();
    assert!(
        cat.vllm
            .values()
            .find(|e| e.mounts.len() == 1 && e.mounts[0].host_path == "/h")
            .is_some()
    );
}

/// A key in the wrong place is not on the screen of whoever reads the error, nor in a log. Where it is and what belongs there is.
#[test]
fn an_error_does_not_say_what_stands_there() {
    let image = format!("reg.test/x@sha256:{}", "a".repeat(64));
    let service = |more: &str| format!("services:\n  pero: {{image: \"{image}\", {more}}}\n");
    for (yaml, says) in [
        (service("env: \"no, expected hush\""), "services pero: "),
        (service("env: hush"), "expected a map"),
        (service("replicas: hush"), "expected u32"),
        (service("replicas: -7"), "invalid value"),
        ("services: hush".to_owned(), "invalid type"),
        ("hush".to_owned(), "invalid type"),
    ] {
        let e = Catalogue::from_yaml(&yaml).unwrap_err().to_string();
        assert!(
            e.contains(says) && !e.contains("hush") && !e.contains("-7"),
            "{e}"
        );
    }
    let bare = archaic_deploy_core::without_value(&"a.b: invalid type: string \"hush\"");
    assert_eq!(bare, "a.b: invalid type");
    // the names of fields stay: they are what one looks for
    let e = Catalogue::from_yaml(&service("replica: 2")).unwrap_err();
    assert!(e.to_string().contains("unknown field `replica`"), "{e}");
    let e = archaic_deploy_core::FleetFile::from_yaml("fleet: f\nhosts: hush\n")
        .unwrap_err()
        .to_string();
    assert!(e.contains("hosts yaml") && !e.contains("hush"), "{e}");
    let e = archaic_deploy_core::DeploymentsFile::from_yaml("hosts: {}\ndeployments: hush\n")
        .unwrap_err()
        .to_string();
    assert!(e.contains("invalid type") && !e.contains("hush"), "{e}");
    let e = archaic_deploy_core::OurFacts::from_yaml("- hush\n")
        .unwrap_err()
        .to_string();
    assert!(e.contains("invalid type") && !e.contains("hush"), "{e}");
}
