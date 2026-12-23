mod support;

use std::time::{Duration, Instant};

use archaic_deploy_catalogue::{Account, Image, Kind, Reading, RegistryCfg, RegistryError};
use archaic_deploy_core::Described;
use serde_json::json;
use support::{All, Fake, description, digest, registry};

fn cfg(f: &Fake, repositories: &[&str]) -> RegistryCfg {
    RegistryCfg {
        host: f.host(),
        plain_http: true,
        repositories: repositories.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn names(images: &[Image]) -> Vec<String> {
    images
        .iter()
        .map(|i| format!("{}:{}", i.repository, i.tags.join(",")))
        .collect()
}

#[tokio::test]
async fn an_image_with_what_it_says_and_without() {
    let f = Fake::start().await;
    f.image(
        "archaic/lines",
        "0.2.0",
        &[(support::LABEL, &description("lines"))],
    );
    f.image("archaic/other", "1", &[]);
    f.image(
        "archaic/broken",
        "1",
        &[(support::LABEL, r#"{"schema": 1}"#)],
    );
    f.image("archaic/unnamed", "1", &[]);
    let l = registry(cfg(
        &f,
        &["archaic/lines", "archaic/other", "archaic/broken"],
    ))
    .all()
    .await
    .unwrap();
    assert!(l.problems.is_empty(), "{:?}", l.problems);
    assert_eq!(
        names(&l.images),
        ["archaic/broken:1", "archaic/lines:0.2.0", "archaic/other:1"]
    );
    assert!(matches!(&l.images[0].described, Described::Bad(w) if w.contains("name")));
    assert!(matches!(&l.images[1].described, Described::Yes(d) if d.name.as_ref() == "lines"));
    assert_eq!(l.images[2].described, Described::No);
    let i = &l.images[1];
    assert_eq!(i.created.as_deref(), Some("2026-12-01T10:00:00Z"));
    // its one layer and its config
    assert!(i.size_bytes > 1000, "{}", i.size_bytes);
    assert_eq!(i.digest, f.digest_of("archaic/lines", "0.2.0"));
    assert_eq!(f.asked("_catalog") + f.asked("unnamed"), 0);
}

#[tokio::test]
async fn every_page_of_the_list_is_read() {
    let f = Fake::start().await;
    f.set(|s| s.page = 2);
    for n in 0..5 {
        f.image("archaic/r0", &format!("t{n}"), &[("n", &n.to_string())]);
    }
    let l = registry(cfg(&f, &["archaic/r0"])).all().await.unwrap();
    assert_eq!(l.images.len(), 5);
    assert_eq!(f.asked("/tags/list"), 3);
    assert!(l.problems.is_empty(), "{:?}", l.problems);
}

#[tokio::test]
async fn one_digest_under_three_tags_is_one_image() {
    let f = Fake::start().await;
    for t in ["0.2.0", "latest", "stable"] {
        f.image("archaic/lines", t, &[]);
    }
    let l = registry(cfg(&f, &["archaic/lines"])).all().await.unwrap();
    assert_eq!(names(&l.images), ["archaic/lines:0.2.0,latest,stable"]);
}

#[tokio::test]
async fn a_broken_tag_does_not_hide_the_others() {
    let f = Fake::start().await;
    f.image("archaic/lines", "good", &[]);
    f.manifest("archaic/lines", "rubbish", b"not json".to_vec());
    f.set(|s| {
        s.tags_without_manifest
            .push(("archaic/lines".into(), "gone".into()))
    });
    let l = registry(cfg(&f, &["archaic/lines", "archaic/none"]))
        .all()
        .await
        .unwrap();
    assert_eq!(names(&l.images), ["archaic/lines:good"]);
    let what: Vec<_> = l.problems.iter().map(|p| p.what.as_str()).collect();
    assert_eq!(
        what,
        [
            "archaic/lines:gone",
            "archaic/lines:rubbish",
            "archaic/none"
        ]
    );
}

#[tokio::test]
async fn a_description_is_read_once_per_digest() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[("a", "1")]);
    f.image("archaic/lines", "2", &[("a", "2")]);
    let r = registry(cfg(&f, &["archaic/lines"]));
    r.all().await.unwrap();
    let blobs = f.asked("/blobs/");
    assert_eq!(blobs, 2);
    f.image("archaic/lines", "3", &[("a", "3")]);
    let l = r.all().await.unwrap();
    assert_eq!(l.images.len(), 3);
    assert_eq!(f.asked("/blobs/"), 3, "only the new one");
    // a tag that moved is seen: tags are asked each time
    f.image("archaic/lines", "1", &[("a", "4")]);
    let l = r.all().await.unwrap();
    let one = l.images.iter().find(|i| i.tags == ["1"]).unwrap();
    assert_eq!(one.digest, f.digest_of("archaic/lines", "1"));
}

#[tokio::test]
async fn an_index_is_pinned_by_its_own_digest() {
    let f = Fake::start().await;
    let amd = f.image(
        "archaic/lines",
        "amd",
        &[(support::LABEL, &description("lines"))],
    );
    let arm = f.image("archaic/lines", "arm", &[]);
    f.set(|s| s.tags.get_mut("archaic/lines").unwrap().clear());
    let entry = |d: &str, os: &str, arch: &str| {
        json!({"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": d, "size": 1,
               "platform": {"os": os, "architecture": arch}})
    };
    let index = json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
        // what a build adds about itself stands here as an image for no machine
        "manifests": [entry(&arm, "linux", "arm64"), entry(&arm, "unknown", "unknown"), entry(&amd, "linux", "amd64")]});
    let index = serde_json::to_vec(&index).unwrap();
    f.manifest("archaic/lines", "1", index.clone());
    let l = registry(cfg(&f, &["archaic/lines"])).all().await.unwrap();
    assert_eq!(l.images.len(), 1, "{:?}", l.problems);
    assert_eq!(l.images[0].digest, digest(&index));
    // what the description was read from
    assert_eq!(l.images[0].image_digest, amd);
    assert_eq!(l.images[0].platform, "linux/amd64");
    assert!(matches!(l.images[0].described, Described::Yes(_)));
}

#[tokio::test]
async fn too_many_tags_are_counted_not_hidden() {
    let f = Fake::start().await;
    for n in 0..7 {
        f.image("archaic/lines", &format!("t{n}"), &[("n", &n.to_string())]);
    }
    let mut c = cfg(&f, &["archaic/lines"]);
    c.max_tags = 5;
    let l = registry(c).all().await.unwrap();
    assert_eq!(l.images.len(), 5);
    assert_eq!(l.problems.len(), 1);
    assert!(l.problems[0].why.contains("2 of 7"), "{:?}", l.problems);
}

#[tokio::test]
async fn a_password_is_asked_for_and_given() {
    let f = Fake::start().await;
    f.set(|s| s.basic = Some(("reader".into(), "s3cret-word".into())));
    f.image("archaic/lines", "1", &[]);
    let mut c = cfg(&f, &["archaic/lines"]);
    match registry(c.clone()).all().await {
        Err(RegistryError::Refused) => {}
        r => panic!("{r:?}"),
    }
    c.account = Some(Account::new("reader", "s3cret-word"));
    assert!(!format!("{c:?}").contains("s3cret-word"));
    let before = f.asked("");
    assert_eq!(registry(c).all().await.unwrap().images.len(), 1);
    // the tags twice, as the first time nobody asked for a password; then digest, manifest, config
    assert_eq!(f.asked("") - before, 5);
}

#[tokio::test]
async fn a_token_is_fetched_from_the_registry_itself() {
    let f = Fake::start().await;
    f.set(|s| s.token_realm = Some(format!("http://{}/token", f.host())));
    f.image("archaic/lines", "1", &[]);
    let mut c = cfg(&f, &["archaic/lines"]);
    c.account = Some(Account::new("reader", "s3cret-word"));
    let l = registry(c).all().await.unwrap();
    assert_eq!(l.images.len(), 1, "{:?}", l.problems);
    assert!(f.asked("/token") > 0);
    // what an account that may only pull is allowed
    assert_eq!(f.asked("GET ") + f.asked("HEAD "), f.asked(""));
}

#[tokio::test]
async fn credentials_go_to_no_other_host() {
    let f = Fake::start().await;
    let other = Fake::start().await;
    f.set(|s| s.token_realm = Some(format!("http://{}/token", other.host())));
    f.image("archaic/lines", "1", &[]);
    let mut c = cfg(&f, &["archaic/lines"]);
    c.account = Some(Account::new("reader", "s3cret-word"));
    let e = registry(c).all().await.unwrap_err();
    assert_eq!(other.asked(""), 0, "nothing was sent there");
    assert!(!e.to_string().contains("s3cret-word"), "{e}");
}

#[tokio::test]
async fn one_closed_repository_does_not_hide_the_others() {
    let f = Fake::start().await;
    f.set(|s| s.closed = vec!["archaic/secret".into()]);
    f.image("archaic/lines", "1", &[]);
    f.image("archaic/secret", "1", &[]);
    let l = registry(cfg(&f, &["archaic/lines", "archaic/secret"]))
        .all()
        .await
        .unwrap();
    assert_eq!(names(&l.images), ["archaic/lines:1"]);
    assert_eq!(l.problems[0].what, "archaic/secret");
    assert_eq!(l.problems[0].kind, Kind::Unread);
    // when nothing at all may be read it is the account
    let l = registry(cfg(&f, &["archaic/secret"])).all().await;
    assert!(matches!(l, Err(RegistryError::Refused)), "{l:?}");
}

#[tokio::test]
async fn a_registry_in_trouble_is_an_error_not_a_shorter_list() {
    for status in [429, 500, 503] {
        let f = Fake::start().await;
        f.image("archaic/lines", "1", &[]);
        f.set(|s| s.manifest_status = status);
        let l = registry(cfg(&f, &["archaic/lines"])).all().await;
        assert!(matches!(l, Err(RegistryError::Other(_))), "{status}: {l:?}");
    }
}

#[tokio::test]
async fn the_next_page_and_a_redirect_lead_to_no_other_host() {
    let f = Fake::start().await;
    let other = Fake::start().await;
    f.image("archaic/lines", "1", &[]);
    for way in ["page", "redirect"] {
        f.set(|s| {
            s.next_page = (way == "page").then(|| format!("http://{}/v2/x", other.host()));
            s.blobs_at = (way == "redirect").then(|| format!("http://{}/x", other.host()));
        });
        let mut c = cfg(&f, &["archaic/lines"]);
        c.account = Some(Account::new("reader", "s3cret-word"));
        let l = registry(c).all().await.unwrap();
        assert!(l.images.is_empty(), "{way}");
        assert!(l.problems[0].why.contains("another host"), "{way}: {l:?}");
        assert_eq!(other.asked(""), 0, "{way}");
    }
}

#[tokio::test]
async fn pages_without_end_do_end() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[]);
    f.set(|s| s.next_page = Some("/v2/archaic/lines/tags/list?n=1".into()));
    let l = registry(cfg(&f, &["archaic/lines"])).all().await.unwrap();
    assert!(l.problems[0].why.contains("pages"), "{l:?}");
}

#[tokio::test]
async fn a_token_that_has_run_out_is_fetched_again() {
    let f = Fake::start().await;
    f.set(|s| s.token_realm = Some(format!("http://{}/token", f.host())));
    f.image("archaic/lines", "1", &[]);
    let r = registry(cfg(&f, &["archaic/lines"]));
    r.all().await.unwrap();
    assert_eq!(f.asked("/token"), 1, "one for the repository");
    f.set(|s| s.token = 1);
    assert_eq!(r.all().await.unwrap().images.len(), 1);
    assert_eq!(f.asked("/token"), 2);
}

#[tokio::test]
async fn an_image_of_wrong_content_is_not_believed() {
    let f = Fake::start().await;
    f.image(
        "archaic/lines",
        "1",
        &[(support::LABEL, &description("lines"))],
    );
    f.set(|s| s.spoil_blobs = true);
    let l = registry(cfg(&f, &["archaic/lines"])).all().await.unwrap();
    assert!(l.images.is_empty());
    assert_eq!(l.problems.len(), 1);
}

#[tokio::test]
async fn a_config_beyond_all_measure_is_not_read() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[("fat", &"x".repeat(5 << 20))]);
    f.image("archaic/lines", "2", &[]);
    let l = registry(cfg(&f, &["archaic/lines"])).all().await.unwrap();
    assert_eq!(names(&l.images), ["archaic/lines:2"]);
    assert!(l.problems[0].why.contains("too big"), "{:?}", l.problems);
}

#[tokio::test]
async fn a_silent_registry_ends_in_time() {
    let f = Fake::start().await;
    f.set(|s| s.hang = true);
    let mut c = cfg(&f, &["archaic/lines"]);
    c.timeout = Duration::from_millis(300);
    let t = Instant::now();
    assert!(matches!(
        registry(c).all().await,
        Err(RegistryError::Silent)
    ));
    assert!(
        t.elapsed() < Duration::from_secs(9),
        "not only after its ten seconds"
    );
}

#[tokio::test]
async fn a_registry_that_is_gone_is_an_error_not_an_empty_list() {
    let c = RegistryCfg {
        host: format!("127.0.0.1:{}", support::free_port()),
        plain_http: true,
        repositories: vec!["archaic/lines".into()],
        ..Default::default()
    };
    assert!(registry(c).all().await.is_err());
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let ok = RegistryCfg {
        host: "registry.example".into(),
        repositories: vec!["archaic/lines".into()],
        ..Default::default()
    };
    let refused = |f: &dyn Fn(&mut RegistryCfg)| {
        let mut c = ok.clone();
        f(&mut c);
        archaic_deploy_catalogue::Registry::new(c).is_err()
    };
    assert!(!refused(&|_| {}));
    assert!(refused(&|c| c.host = "https://registry.example".into()));
    assert!(refused(&|c| c.host = "registry.example/archaic".into()));
    assert!(refused(&|c| c.host = String::new()));
    assert!(refused(&|c| c.repositories.clear()));
    let trust = |c: &mut RegistryCfg, u: &str| c.token_origins = vec![u.parse().unwrap()];
    assert!(!refused(&|c| trust(c, "https://auth.registry.example")));
    assert!(refused(&|c| trust(c, "http://auth.registry.example")));
    assert!(refused(&|c| c.repositories = vec!["archaic/".into()]));
}

/// Who keeps the readings reads in a task of its own.
#[tokio::test]
async fn it_can_be_read_in_the_background() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[]);
    let r = registry(cfg(&f, &["archaic/lines"]));
    let l = tokio::spawn(async move { r.read().await.unwrap() });
    assert!(matches!(l.await.unwrap(), Reading::Whole(l) if l.images.len() == 1));
}
