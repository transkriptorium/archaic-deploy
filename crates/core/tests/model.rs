use archaic_deploy_core::*;
use serde_json::json;

fn serves() -> ServesModels {
    serde_json::from_value(json!({
        "tasks": ["line-reading"], "formats": ["torch", "onnx"], "architectures": ["crnn"],
        "max_mib": 200, "path": "/models/current"
    }))
    .unwrap()
}

fn tag(v: &str) -> Option<Fact> {
    Some(Fact {
        value: v.into(),
        from: Said::Tag,
    })
}

fn facts() -> ModelFacts {
    ModelFacts {
        task: tag("line-reading"),
        format: tag("torch"),
        architecture: tag("crnn"),
        size_bytes: Some(143 << 20),
        ..Default::default()
    }
}

fn misfit(what: Misfits, wants: &[&str], has: Option<&str>) -> Misfit {
    Misfit {
        code: what,
        wants: wants.iter().map(|s| s.to_string()).collect(),
        has: has.map(str::to_owned),
    }
}

#[test]
fn a_model_that_fits() {
    assert_eq!(fits(&serves(), &facts()), Ok(()));
    // exactly as big as it may be
    let mut f = facts();
    f.size_bytes = Some(200 << 20);
    assert_eq!(fits(&serves(), &f), Ok(()));
    // a service that takes any architecture and any size asks for neither
    let mut s = serves();
    s.architectures.clear();
    s.max_mib = None;
    f.architecture = None;
    f.size_bytes = None;
    assert_eq!(fits(&s, &f), Ok(()));
}

#[test]
fn each_reason_is_named() {
    let f = ModelFacts {
        task: tag("layout"),
        format: tag("safetensors"),
        architecture: tag("detr"),
        size_bytes: Some((200 << 20) + 1),
        ..Default::default()
    };
    assert_eq!(
        fits(&serves(), &f).unwrap_err(),
        [
            misfit(Misfits::Task, &["line-reading"], Some("layout")),
            misfit(Misfits::Format, &["torch", "onnx"], Some("safetensors")),
            misfit(Misfits::Architecture, &["crnn"], Some("detr")),
            misfit(Misfits::SizeMib, &["200"], Some("201")),
        ]
    );
}

#[test]
fn what_is_not_said_does_not_fit() {
    let e = fits(&serves(), &ModelFacts::default()).unwrap_err();
    assert_eq!(e.len(), 4);
    assert!(e.iter().all(|m| m.has.is_none()));
    assert_eq!(
        serde_json::to_value(&e[3]).unwrap(),
        json!({"code": "size_mib", "wants": ["200"], "has": null})
    );
}

fn file(path: &str, sha: &str) -> ModelFile {
    ModelFile {
        path: path.into(),
        size: 3,
        sha256: Some(sha.repeat(64)),
    }
}

#[test]
fn the_digest_does_not_depend_on_the_order() {
    let (a, b) = (file("model.pt", "a"), file("sub/config.json", "b"));
    let d = digest_of(&[a.clone(), b.clone()]).unwrap();
    assert_eq!(digest_of(&[b.clone(), a.clone()]).unwrap(), d);
    // sha256 of "aaa...  3  model.pt\nbbb...  3  sub/config.json\n", as `sha256sum` gives it
    assert_eq!(
        d,
        "sha256:51e4d2b27cb14298b1f72b4bce702f8edf2648ac7caa3f01d1770e1186ee83e8"
    );
    // each part of it counts
    let mut c = b.clone();
    c.path = "sub/other.json".into();
    assert_ne!(digest_of(&[a.clone(), c]).unwrap(), d);
    let mut c = b.clone();
    c.size = 4;
    assert_ne!(digest_of(&[a.clone(), c]).unwrap(), d);
    assert_ne!(digest_of(&[a, file("sub/config.json", "c")]).unwrap(), d);
}

#[test]
fn a_model_without_all_its_sums_has_no_digest() {
    let mut f = file("model.pt", "a");
    f.sha256 = None;
    assert!(
        digest_of(&[f])
            .unwrap_err()
            .to_string()
            .contains("model.pt")
    );
    assert!(digest_of(&[]).is_err());
    assert!(
        digest_of(&[file("model.pt", "A")]).is_err(),
        "not lower case"
    );
    assert!(
        digest_of(&[file("a", "a"), file("a", "b")]).is_err(),
        "twice"
    );
}

#[test]
fn a_path_that_leaves_the_folder_is_refused() {
    for p in [
        "",
        "/etc/passwd",
        "../x",
        "a/../../x",
        "a//b",
        "./a",
        "a/",
        "a\\b",
        "a\nb",
        "a\u{202e}b",
        "..",
    ] {
        assert!(check_model_path(p).is_err(), "{p:?}");
        assert!(digest_of(&[file(p, "a")]).is_err(), "{p:?}");
    }
    for p in ["model.pt", "a/b c/ñ.json", "..a", "a/.hidden"] {
        assert!(check_model_path(p).is_ok(), "{p}");
    }
    assert!(check_model_path(&"a/".repeat(600)).is_err());
}

#[test]
fn a_version_or_an_alias() {
    let ask = |s: &str| s.parse::<VersionAsk>();
    assert_eq!(ask("3").unwrap(), VersionAsk::Exact("3".into()));
    assert_eq!(
        ask("@inference").unwrap(),
        VersionAsk::Alias("inference".into())
    );
    assert_eq!(ask("@inference").unwrap().to_string(), "@inference");
    for bad in ["", "@", "a b", "@a/b", "3\n"] {
        assert!(ask(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn nc_licences_are_not_commercial() {
    let c = |licence: Option<&str>, said: Option<&str>| {
        let f = ModelFacts {
            licence: licence.and_then(tag),
            commercial: said.and_then(tag),
            ..Default::default()
        };
        f.may_be_hosted()
    };
    for l in ["Apache-2.0", "apache-2.0", "MIT", "BSD-3-Clause"] {
        assert_eq!(c(Some(l), None), Commercial::Yes, "{l}");
    }
    for l in [
        "CC-BY-NC-4.0",
        "cc-by-nc-sa-4.0",
        "PolyForm-Noncommercial-1.0.0",
    ] {
        assert_eq!(c(Some(l), None), Commercial::No, "{l}");
    }
    // nothing is guessed: `nc` inside a word is no NC
    for l in [
        None,
        Some("other"),
        Some("CC-BY-4.0"),
        Some("Tencent"),
        Some("MIT-like, see card"),
    ] {
        assert_eq!(c(l, None), Commercial::Unknown, "{l:?}");
    }
    // the author's word goes before what we make of the name
    assert_eq!(c(Some("MIT"), Some("no")), Commercial::No);
    assert_eq!(c(Some("other"), Some("yes")), Commercial::Yes);
    assert_eq!(c(Some("MIT"), Some("perhaps")), Commercial::Unknown);
}

#[test]
fn a_tag_wins_over_our_file_fact_by_fact() {
    let ours = OurFacts::from_yaml(
        "- {source: mlflow, name: lines-htr, task: line-reading, format: onnx, licence: MIT}\n\
         - {source: mlflow, name: lines-htr, version: 3, format: torch, data: minutes}\n\
         - {source: huggingface, name: lines-htr, architecture: vit}\n",
    )
    .unwrap();
    let mut f = ModelFacts {
        licence: tag("Apache-2.0"),
        ..Default::default()
    };
    ours.fill("mlflow", "lines-htr", "3", &mut f);
    let of = |f: &Option<Fact>| f.as_ref().map(|f| (f.value.clone(), f.from));
    assert_eq!(of(&f.licence), Some(("Apache-2.0".into(), Said::Tag)));
    assert_eq!(of(&f.task), Some(("line-reading".into(), Said::File)));
    // the entry for this very version goes before the one for all
    assert_eq!(of(&f.format), Some(("torch".into(), Said::File)));
    assert_eq!(of(&f.data), Some(("minutes".into(), Said::File)));
    assert_eq!(f.architecture, None, "another source's model");
    let mut f = ModelFacts::default();
    ours.fill("mlflow", "lines-htr", "2", &mut f);
    assert_eq!(of(&f.format), Some(("onnx".into(), Said::File)));
}

/// A card says what its author calls it, and only we know what one of our services can read.
#[test]
fn our_file_wins_over_a_card_and_not_over_the_files_themselves() {
    let ours = OurFacts::from_yaml(
        "- {source: huggingface, name: org/x, task: line-reading, format: onnx, licence: MIT}\n\
         - {source: huggingface, name: org/x, version: abc, task: layout}\n",
    )
    .unwrap();
    let mut f = ModelFacts {
        task: Fact::new("image-text-to-text", Said::Card),
        format: Fact::new("torch", Said::Files),
        architecture: Fact::new("vit", Said::Card),
        ..Default::default()
    };
    ours.fill("huggingface", "org/x", "abc", &mut f);
    let of = |f: &Option<Fact>| f.as_ref().map(|f| (f.value.clone(), f.from));
    assert_eq!(of(&f.task), Some(("layout".into(), Said::File)));
    assert_eq!(of(&f.format), Some(("torch".into(), Said::Files)));
    // what we don't say stays
    assert_eq!(of(&f.architecture), Some(("vit".into(), Said::Card)));
}

#[test]
fn our_file_is_read_strictly() {
    for bad in [
        "- {source: mlflow, name: a, tsk: x}",
        "- {source: mlflow, task: x}",
        "- {source: mlflow, name: a, commercial: perhaps}",
        "- {source: mlflow, name: a, task: x}\n- {source: mlflow, name: a, task: y}",
    ] {
        assert!(OurFacts::from_yaml(bad).is_err(), "{bad}");
    }
    assert!(OurFacts::from_yaml("[]").is_ok());
}
