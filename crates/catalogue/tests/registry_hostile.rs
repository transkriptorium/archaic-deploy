//! A registry, or whoever may push to it, that is broken or means harm.

mod support;

use archaic_deploy_catalogue::{Image, RegistryCfg};
use serde_json::{Value, json};
use support::{Fake, LABEL, description, digest, image, registry};

fn cfg(f: &Fake) -> RegistryCfg {
    RegistryCfg {
        host: f.host(),
        plain_http: true,
        repositories: vec!["archaic/lines".into()],
        ..Default::default()
    }
}

fn tags(images: &[Image]) -> Vec<&str> {
    let mut t: Vec<_> = images
        .iter()
        .flat_map(|i| i.tags.iter().map(String::as_str))
        .collect();
    t.sort();
    t
}

/// An index's entry for linux/amd64.
fn amd64(d: &str, variant: Option<&str>) -> Value {
    json!({"digest": d, "size": 1,
           "platform": {"os": "linux", "architecture": "amd64", "variant": variant}})
}

fn index(entries: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": entries})).unwrap()
}

#[tokio::test]
async fn of_several_for_amd64_the_plain_one_is_taken_and_named() {
    let f = Fake::start().await;
    let plain = f.untagged("amd64", &[("n", "plain")]);
    let v3 = f.untagged("amd64", &[("n", "v3")]);
    let both = index(vec![amd64(&v3, Some("v3")), amd64(&plain, None)]);
    f.manifest("archaic/lines", "both", both);
    f.manifest("archaic/lines", "v3", index(vec![amd64(&v3, Some("v3"))]));
    // two that nothing tells apart: a machine could run the other one
    let twice = index(vec![amd64(&v3, None), amd64(&plain, None)]);
    f.manifest("archaic/lines", "twice", twice);
    let l = registry(cfg(&f)).read().await.unwrap();
    let of = |t: &str| l.images.iter().find(|i| i.tags == [t]).unwrap();
    assert_eq!(of("both").image_digest, plain);
    assert_eq!(of("both").platform, "linux/amd64");
    assert_eq!(of("v3").image_digest, v3);
    assert_eq!(of("v3").platform, "linux/amd64/v3");
    assert_eq!(l.problems.len(), 1);
    assert_eq!(l.problems[0].what, "archaic/lines:twice");
}

#[tokio::test]
async fn an_image_for_another_machine_is_not_ours() {
    let f = Fake::start().await;
    let arm = f.untagged("arm64", &[(LABEL, &description("lines"))]);
    f.tag("archaic/lines", "1", &arm);
    // an index that lies about it
    f.manifest("archaic/lines", "2", index(vec![amd64(&arm, None)]));
    let l = registry(cfg(&f)).read().await.unwrap();
    assert!(l.images.is_empty(), "{:?}", l.images);
    assert_eq!(l.problems.len(), 2);
    for p in &l.problems {
        assert!(p.why.contains("linux/amd64"), "{l:?}");
    }
}

#[tokio::test]
async fn a_manifest_that_is_two_things_is_refused() {
    let f = Fake::start().await;
    let good = f.untagged("amd64", &[(LABEL, &description("lines"))]);
    let (config, manifest, _) = image(&[("archaic-deploy.fleet", "main")]);
    f.set(|s| drop(s.content.insert(digest(&config), config.clone())));
    let mut both: Value = serde_json::from_slice(&manifest).unwrap();
    both["manifests"] = json!([amd64(&good, None)]);
    f.manifest("archaic/lines", "both", serde_json::to_vec(&both).unwrap());
    // and an index within an index
    let inner = digest(&index(vec![amd64(&good, None)]));
    f.set(|s| {
        drop(
            s.content
                .insert(inner.clone(), index(vec![amd64(&good, None)])),
        )
    });
    f.manifest("archaic/lines", "deep", index(vec![amd64(&inner, None)]));
    let l = registry(cfg(&f)).read().await.unwrap();
    assert!(l.images.is_empty(), "{:?}", l.images);
    assert_eq!(l.problems.len(), 2);
}

#[tokio::test]
async fn the_newest_versions_are_kept_when_there_are_too_many() {
    let f = Fake::start().await;
    let all = [
        "0.9.0",
        "0.10.0",
        "v0.11.0",
        "0.11.0-rc1",
        "1.0",
        "aaa",
        "main-0a1b",
        "latest",
    ];
    for t in all {
        f.image("archaic/lines", t, &[("n", t)]);
    }
    let mut c = cfg(&f);
    c.max_tags = 5;
    let r = registry(c.clone());
    let l = r.read().await.unwrap();
    assert_eq!(
        tags(&l.images),
        ["0.10.0", "0.11.0-rc1", "0.9.0", "1.0", "v0.11.0"]
    );
    assert!(l.problems[0].why.contains("3 of 8"), "{:?}", l.problems);
    c.max_tags = 2;
    let l = registry(c).read().await.unwrap();
    assert_eq!(tags(&l.images), ["1.0", "v0.11.0"]);
    // what is gone is forgotten, also in a repository that is always over the limit
    assert_eq!(r.remembered(), 5);
    f.image("archaic/lines", "1.0", &[("n", "another")]);
    r.read().await.unwrap();
    assert_eq!(r.remembered(), 5);
}

#[tokio::test]
async fn a_tag_that_is_a_path_reads_nothing() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[]);
    f.image("secret/other", "1", &[]);
    let long = "x".repeat(129);
    let bad = [
        "../../../secret/other/manifests/1",
        "a\u{202e}b",
        "a b",
        ".x",
        "-x",
        "",
        &long,
        "a?b=c",
        "a%2fb",
    ];
    f.set(|s| {
        s.tags_without_manifest = bad.map(|t| ("archaic/lines".into(), t.into())).to_vec();
    });
    let l = registry(cfg(&f)).read().await.unwrap();
    assert_eq!(tags(&l.images), ["1"]);
    assert_eq!(f.asked("secret"), 0);
    assert_eq!(f.asked("/manifests/"), 2, "of the good one alone");
    let said = format!("{:?}", l.problems);
    assert!(said.contains("9 names"), "{said}");
    assert!(!said.contains("202e"), "{said}");
}

#[tokio::test]
async fn one_sick_tag_does_not_hide_the_others() {
    for status in [500, 503] {
        let f = Fake::start().await;
        f.image("archaic/lines", "1", &[]);
        f.image("archaic/lines", "2", &[("n", "2")]);
        f.set(|s| {
            s.sick_tags.insert("2".into(), status);
        });
        let l = registry(cfg(&f)).read().await.unwrap();
        assert_eq!(tags(&l.images), ["1"]);
        assert_eq!(l.problems[0].what, "archaic/lines:2");
        // when it asks for patience the rest would only be refused as well
        f.set(|s| {
            s.sick_tags.insert("2".into(), 429);
        });
        assert!(registry(cfg(&f)).read().await.is_err());
    }
}

#[tokio::test]
async fn a_token_beyond_all_measure_is_not_read() {
    let f = Fake::start().await;
    f.set(|s| {
        s.token_realm = Some(format!("http://{}/token", f.host()));
        s.fat_token = 5 << 20;
    });
    f.image("archaic/lines", "1", &[]);
    let e = registry(cfg(&f)).read().await.unwrap_err();
    assert!(e.to_string().contains("too big"), "{e}");
}

#[tokio::test]
async fn more_tags_than_can_be_are_not_gathered() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[]);
    f.set(|s| {
        s.page = 8000;
        s.tags_without_manifest = (0..40_000)
            .map(|n| ("archaic/lines".into(), format!("t{n}")))
            .collect();
    });
    let l = registry(cfg(&f)).read().await.unwrap();
    let why = &l.problems[0].why;
    assert!(why.contains("more than 20000"), "{why}");
    assert_eq!(f.asked("/tags/list"), 3, "no page after the limit");
}

#[tokio::test]
async fn blobs_on_another_host_are_said_once() {
    let f = Fake::start().await;
    for t in ["1", "2", "3"] {
        f.image("archaic/lines", t, &[("n", t)]);
    }
    f.set(|s| s.blobs_at = Some("http://blobs.registry.example/x".into()));
    let l = registry(cfg(&f)).read().await.unwrap();
    assert_eq!(l.problems.len(), 1, "{:?}", l.problems);
    assert_eq!(l.problems[0].what, f.host());
}

#[test]
fn a_repository_has_the_official_form() {
    let ok = |r: &str| {
        archaic_deploy_catalogue::Registry::new(RegistryCfg {
            host: "registry.example".into(),
            repositories: vec![r.into()],
            ..Default::default()
        })
        .is_ok()
    };
    let long = "a".repeat(256);
    for r in [
        "archaic/",
        "archaic/../x",
        "archaic/a..b",
        "archaic/x-",
        "a/_b",
        "a___b",
        "A/b",
        "",
        &long,
    ] {
        assert!(!ok(r), "{r}");
    }
    for r in ["a", "archaic/deploy-pero", "a__b/c.d", "a--b"] {
        assert!(ok(r), "{r}");
    }
}
