//! A registry, or whoever may push to it, that is broken or means harm.

mod support;

use std::time::Duration;

use archaic_deploy_catalogue::{Has, Image, Kind, Reading, RegistryCfg, RegistryError};
use serde_json::{Value, json};
use support::{All, Fake, LABEL, description, digest, image, registry};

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
    let l = registry(cfg(&f)).all().await.unwrap();
    let of = |t: &str| l.images.iter().find(|i| i.tags == [t]).unwrap();
    assert_eq!(of("both").image_digest, plain);
    assert_eq!(of("both").platform, "linux/amd64");
    assert_eq!(of("v3").image_digest, v3);
    assert_eq!(of("v3").platform, "linux/amd64/v3");
    assert_eq!(l.problems.len(), 1);
    assert_eq!(l.problems[0].what, "archaic/lines:twice");
    assert_eq!(
        l.problems[0].kind,
        Kind::Gone,
        "it was read, and cannot be used"
    );
}

#[tokio::test]
async fn an_image_for_another_machine_is_not_ours() {
    let f = Fake::start().await;
    let arm = f.untagged("arm64", &[(LABEL, &description("lines"))]);
    f.tag("archaic/lines", "1", &arm);
    // an index that lies about it
    f.manifest("archaic/lines", "2", index(vec![amd64(&arm, None)]));
    let l = registry(cfg(&f)).all().await.unwrap();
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
    let l = registry(cfg(&f)).all().await.unwrap();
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
    let l = r.all().await.unwrap();
    assert_eq!(
        tags(&l.images),
        ["0.10.0", "0.11.0-rc1", "1.0", "latest", "v0.11.0"]
    );
    assert!(l.problems[0].why.contains("3 of 8"), "{:?}", l.problems);
    assert_eq!(l.problems[0].kind, Kind::Note);
    c.max_tags = 2;
    let l = registry(c).all().await.unwrap();
    assert_eq!(tags(&l.images), ["1.0", "latest"]);
    // what is gone is forgotten, also in a repository that is always over the limit
    assert_eq!(r.remembered(), 5);
    f.image("archaic/lines", "1.0", &[("n", "another")]);
    r.all().await.unwrap();
    assert_eq!(r.remembered(), 5);
}

#[tokio::test]
async fn latest_is_always_read_and_signatures_never() {
    let f = Fake::start().await;
    for t in ["3.0", "2.0", "1.0", "latest", "main-0a1b"] {
        f.image("archaic/lines", t, &[("n", t)]);
    }
    let of = "a".repeat(64);
    for end in ["", ".sig", ".att", ".sbom"] {
        // no images, and read as ones each would be a problem
        f.manifest(
            "archaic/lines",
            &format!("sha256-{of}{end}"),
            b"{}".to_vec(),
        );
    }
    let mut c = cfg(&f);
    c.max_tags = 3;
    let l = registry(c).all().await.unwrap();
    assert_eq!(tags(&l.images), ["2.0", "3.0", "latest"]);
    assert_eq!(l.problems.len(), 1, "{:?}", l.problems);
    assert!(l.problems[0].why.contains("2 of 5"), "{:?}", l.problems);
}

/// Whoever keeps the last reading must not put half of one, or none, in its place without knowing.
#[tokio::test]
async fn a_reading_says_whether_it_is_whole() {
    let f = Fake::start().await;
    for t in ["1", "2"] {
        f.image("archaic/lines", t, &[("n", t)]);
    }
    let mut c = cfg(&f);
    let whole = registry(c.clone()).read().await;
    assert!(matches!(whole, Ok(Reading::Whole(_))), "{whole:?}");
    // tags left out by the limit are no failure, and still not all there is
    c.max_tags = 1;
    let part = registry(c.clone()).read().await;
    assert!(
        matches!(&part, Ok(Reading::Partly(l)) if l.problems[0].kind == Kind::Note),
        "{part:?}"
    );
    c.max_tags = 500;
    f.manifest("archaic/lines", "3", b"rubbish".to_vec());
    let part = registry(c.clone()).read().await;
    assert!(
        matches!(&part, Ok(Reading::Partly(l)) if l.images.len() == 2),
        "{part:?}"
    );
    // nothing at all could be read: no empty list
    f.set(|s| s.blobs_at = Some("http://blobs.registry.example/x".into()));
    match registry(c.clone()).read().await {
        Err(RegistryError::Nothing(p)) => assert_eq!(p.len(), 2, "{p:?}"),
        r => panic!("{r:?}"),
    }
    // a repository that is really empty is read whole
    f.set(|s| s.tags.get_mut("archaic/lines").unwrap().clear());
    let whole = registry(c).read().await;
    assert!(
        matches!(&whole, Ok(Reading::Whole(l)) if l.images.is_empty()),
        "{whole:?}"
    );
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
    let l = registry(cfg(&f)).all().await.unwrap();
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
        let l = registry(cfg(&f)).all().await.unwrap();
        assert_eq!(tags(&l.images), ["1"]);
        assert_eq!(l.problems[0].what, "archaic/lines:2");
        // when it asks for patience the rest would only be refused as well
        f.set(|s| {
            s.sick_tags.insert("2".into(), 429);
        });
        assert!(registry(cfg(&f)).all().await.is_err());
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
    let e = registry(cfg(&f)).all().await.unwrap_err();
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
    let l = registry(cfg(&f)).all().await.unwrap();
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
    let l = registry(cfg(&f)).all().await.unwrap();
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

/// Whoever keeps the last reading throws away what is gone, so that is said only of what is clear.
#[tokio::test]
async fn only_what_is_clearly_so_is_gone() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[]);
    let of = async |sick: Option<u16>| {
        f.set(|s| {
            s.sick_tags.clear();
            s.sick_tags.extend(sick.map(|c| ("2".to_owned(), c)));
        });
        let l = registry(cfg(&f)).all().await.unwrap();
        assert_eq!(l.problems[0].what, "archaic/lines:2");
        l.problems[0].kind
    };
    // a page of something in between, instead of the manifest
    f.manifest("archaic/lines", "2", b"<html>back soon</html>".to_vec());
    assert_eq!(of(None).await, Kind::Unread);
    f.manifest("archaic/lines", "2", index(vec![]));
    assert_eq!(of(None).await, Kind::Gone, "read whole, and nothing for us");
    for (status, kind) in [
        (404, Kind::Unread),
        (401, Kind::Unread),
        (403, Kind::Unread),
        (408, Kind::Unread),
        (410, Kind::Unread),
        (500, Kind::Unread),
    ] {
        assert_eq!(of(Some(status)).await, kind, "{status}");
    }
    // content that is another one, or not there: the tag itself is
    f.set(|s| s.sick_tags.clear());
    let d = f.image("archaic/lines", "2", &[("n", "2")]);
    f.set(|s| drop(s.content.insert(d.clone(), b"{}".to_vec())));
    assert_eq!(of(None).await, Kind::Unread);
    // its settings are not there, and the tag is
    let (config, _, _) = support::image(&[("n", "3")]);
    f.image("archaic/lines", "2", &[("n", "3")]);
    f.set(|s| drop(s.content.remove(&digest(&config))));
    assert_eq!(of(None).await, Kind::Unread);
}

/// For those that an earlier reading had and the last one does not mention.
#[tokio::test]
async fn tags_can_be_asked_for_by_their_names() {
    let f = Fake::start().await;
    let d = f.image("archaic/lines", "1", &[]);
    let r = registry(cfg(&f));
    let have = async |all: &[(&str, &str)]| {
        let own = |(a, b): &(&str, &str)| (a.to_string(), b.to_string());
        let all: Vec<_> = all.iter().map(own).collect();
        r.have(&all).await
    };
    let l = "archaic/lines";
    let there = Has::There(d);
    assert_eq!(
        have(&[(l, "1"), (l, "3")]).await,
        [there.clone(), Has::Gone]
    );
    // only what the settings name is ever asked for, and no name is a path
    let before = f.asked("");
    let odd = have(&[("archaic/other", "1"), (l, "../x")]).await;
    assert_eq!(odd, [Has::Unknown, Has::Unknown]);
    assert_eq!(f.asked(""), before);
    // something in front of it that knows only 404
    f.set(|s| s.all = Some((404, "404 page not found")));
    assert_eq!(have(&[(l, "1")]).await, [Has::Unknown]);
    let e = registry(cfg(&f)).read().await;
    let Err(RegistryError::Nothing(p)) = &e else {
        panic!("{e:?}")
    };
    assert!(p.iter().all(|p| p.kind == Kind::Unread), "{p:?}");
}

/// Five hundred tags are not asked for one by one when nobody answers.
#[tokio::test]
async fn a_registry_that_does_not_answer_is_not_asked_five_hundred_times() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[]);
    let many: Vec<_> = (0..500)
        .map(|n| ("archaic/lines".to_owned(), format!("{n}")))
        .collect();
    let mut c = cfg(&f);
    c.timeout = Duration::from_millis(300);
    let r = registry(c);
    f.set(|s| s.all = Some((503, "")));
    assert_eq!(r.have(&many).await, vec![Has::Unknown; 500]);
    assert!(f.asked("") <= 8, "{}", f.asked(""));
    f.set(|s| s.all = Some((429, "")));
    let before = f.asked("");
    r.have(&many).await;
    assert!(f.asked("") - before <= 8);
    f.set(|s| (s.all, s.hang) = (None, true));
    let begun = std::time::Instant::now();
    assert_eq!(r.have(&many).await, vec![Has::Unknown; 500]);
    // one after the other it would be ten seconds for each
    assert!(begun.elapsed() < Duration::from_secs(60));
}

#[tokio::test]
async fn a_list_that_is_cut_makes_nothing_gone() {
    let f = Fake::start().await;
    f.image("archaic/lines", "1", &[]);
    f.image("archaic/other", "1", &[]);
    let mut c = cfg(&f);
    c.repositories.push("archaic/other".into());
    // a next page without end
    f.set(|s| {
        s.page = 1;
        s.next_page = Some("/v2/archaic/lines/tags/list?n=1".into());
    });
    let r = registry(c).read().await;
    let problems = match r {
        Ok(Reading::Whole(l) | Reading::Partly(l)) => l.problems,
        Err(RegistryError::Nothing(p)) => p,
        Err(e) => panic!("{e}"),
    };
    assert!(!problems.is_empty());
    assert!(
        problems.iter().all(|p| p.kind == Kind::Unread),
        "{problems:?}"
    );
}

/// The order is the same each time, so whatever stands before the others for good must not hide them for good.
#[tokio::test]
async fn one_that_never_answers_hides_no_other() {
    let f = Fake::start().await;
    let d = f.image("archaic/lines", "there", &[]);
    f.set(|s| s.sick_tags.extend([("sick".to_owned(), 500)]));
    let own = |repo: &str, tag: &str| (repo.to_owned(), tag.to_owned());
    // no longer in the settings, not asked for
    let mut all: Vec<_> = (0..20)
        .map(|n| own("archaic/away", &format!("{n}")))
        .collect();
    all.push(own("archaic/lines", "sick"));
    all.push(own("archaic/lines", "there"));
    all.extend((0..200).map(|n| own("archaic/lines", &format!("{n}"))));
    let have = registry(cfg(&f)).have(&all).await;
    assert!(have[..21].iter().all(|h| *h == Has::Unknown));
    assert_eq!(have[21], Has::There(d));
    assert!(have[22..].iter().all(|h| *h == Has::Gone));
    assert_eq!(f.asked("archaic/away"), 0);
}
