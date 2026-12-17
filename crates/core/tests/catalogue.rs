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
