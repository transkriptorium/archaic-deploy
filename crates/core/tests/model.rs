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
        "Archive Non-Commercial 2.0",
        "for non commercial use",
        "NONCOMMERCIAL",
    ] {
        assert_eq!(c(Some(l), None), Commercial::No, "{l}");
    }
    // nothing is guessed: `nc` inside a word is no NC
    for l in [
        None,
        Some("other"),
        Some("CC-BY-4.0"),
        Some("Tencent"),
        Some("a commercial non"),
        Some("MIT-like, see card"),
    ] {
        assert_eq!(c(l, None), Commercial::Unknown, "{l:?}");
    }
    // the author's word goes before what we make of the name
    assert_eq!(c(Some("MIT"), Some("no")), Commercial::No);
    assert_eq!(c(Some("other"), Some("yes")), Commercial::Yes);
    assert_eq!(c(Some("MIT"), Some("perhaps")), Commercial::Unknown);
    for yes in ["yes", "Yes", "TRUE", "true"] {
        assert_eq!(c(None, Some(yes)), Commercial::Yes, "{yes}");
        // a yes and a licence that forbids it: nobody knows which of the two is wrong
        assert_eq!(
            c(Some("cc-by-nc-4.0"), Some(yes)),
            Commercial::Contradiction
        );
    }
    for no in ["no", "No", "FALSE", "false"] {
        assert_eq!(c(Some("MIT"), Some(no)), Commercial::No, "{no}");
    }
    assert_eq!(c(Some("cc-by-nc-4.0"), Some("perhaps")), Commercial::No);
}

#[test]
fn a_tag_wins_over_our_file_but_for_the_licence() {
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
    assert_eq!(of(&f.licence), Some(("MIT".into(), Said::File)));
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
        "- {source: mlflow, name: a, commercial: 1}",
        "- {source: mlflow, name: a, commercial: yes, reason: \" \"}",
        "- {source: mlflow, name: a, task: x}\n- {source: mlflow, name: a, task: y}",
    ] {
        assert!(OurFacts::from_yaml(bad).is_err(), "{bad}");
    }
    assert!(OurFacts::from_yaml("[]").is_ok());
}

/// Whether a model may earn money hangs on this. Each line: what the source says (licence, `commercial`), who says it, our entry, and
/// what comes out.
#[test]
fn who_wins_when_they_do_not_agree() {
    use Commercial::*;
    const NC: &str = "cc-by-nc-4.0";
    let (t, c) = (Said::Tag, Said::Card);
    for (licence, word, from, ours, want) in [
        // our no wins over every yes, also when it is only the licence that says it
        ("MIT", "yes", t, "commercial: no", No),
        ("MIT", "yes", t, "commercial: false", No),
        ("MIT", "yes", t, "licence: cc-by-nc-4.0", No),
        ("MIT", "", c, "licence: cc-by-nc-4.0", No),
        // our yes wins over a no
        ("other", "no", t, "commercial: yes", Yes),
        ("other", "no", t, "commercial: true", Yes),
        // over a licence that forbids it only with a reason
        (NC, "", c, "commercial: yes", Contradiction),
        (NC, "no", t, "commercial: yes", Contradiction),
        (
            NC,
            "",
            c,
            "commercial: yes, reason: contract 12 with the author",
            Yes,
        ),
        (NC, "", t, "licence: MIT", Contradiction),
        (NC, "yes", t, "licence: MIT", Contradiction),
        (NC, "", t, "licence: MIT, reason: the card was wrong", Yes),
        (
            "",
            "",
            t,
            "licence: cc-by-nc-4.0, commercial: yes",
            Contradiction,
        ),
        (
            "",
            "",
            t,
            "licence: cc-by-nc-4.0, commercial: yes, reason: contract 12",
            Yes,
        ),
        // a licence of ours that says neither makes no yes of it
        (NC, "", t, "licence: special terms", No),
        // a no of the source stays when our file only names a free licence
        ("", "no", t, "licence: MIT", No),
        // a reason is for our own yes, and not for that of somebody else
        ("", "yes", t, "licence: cc-by-nc-4.0, reason: because", No),
        (
            NC,
            "yes",
            t,
            "licence: MIT, reason: the card was wrong",
            Yes,
        ),
        // a reason alone changes nothing
        (
            NC,
            "yes",
            t,
            "data: minutes, reason: because",
            Contradiction,
        ),
    ] {
        let mut f = ModelFacts {
            licence: Fact::new(licence, from),
            commercial: Fact::new(word, from),
            ..Default::default()
        };
        let ours = format!("- {{source: folder, name: invented, {ours}}}");
        let ours = OurFacts::from_yaml(&ours).unwrap();
        ours.fill("folder", "invented", "1", &mut f);
        assert_eq!(f.may_be_hosted(), want, "{licence} {word} {ours:?}");
    }
}

/// The entry for this very version goes before the one for all, and brings its own reason.
#[test]
fn the_reason_belongs_to_the_word_that_counts() {
    let ours = OurFacts::from_yaml(
        "- {source: folder, name: invented, version: 1, commercial: yes}\n\
         - {source: folder, name: invented, commercial: yes, reason: contract 12}\n",
    )
    .unwrap();
    let of = |version: &str| {
        let mut f = ModelFacts {
            licence: Fact::new("cc-by-nc-4.0", Said::Card),
            ..Default::default()
        };
        ours.fill("folder", "invented", version, &mut f);
        let from = f.commercial.as_ref().map(|c| c.from);
        (f.may_be_hosted(), f.reason, from, f.licence.unwrap().from)
    };
    let (file, card) = (Some(Said::File), Said::Card);
    assert_eq!(of("1"), (Commercial::Contradiction, None, file, card));
    let reason = Some("contract 12".into());
    assert_eq!(of("2"), (Commercial::Yes, reason, file, card));
    // what the entry for all adds does not take the reason away
    let ours = OurFacts::from_yaml(
        "- {source: folder, name: invented, version: 1, commercial: yes, reason: contract 12}\n\
         - {source: folder, name: invented, licence: cc-by-nc-4.0}\n",
    )
    .unwrap();
    let mut f = ModelFacts::default();
    ours.fill("folder", "invented", "1", &mut f);
    assert_eq!(f.may_be_hosted(), Commercial::Yes, "{f:?}");
}

#[test]
fn what_a_model_says_is_compared_without_regard_to_case() {
    let mut s = serves();
    s.architectures = vec!["GATv2".into()];
    let mut f = facts();
    f.architecture = tag("gatv2");
    assert_eq!(fits(&s, &f), Ok(()));
    f.task = tag("Line-Reading");
    f.format = tag("TORCH");
    assert_eq!(fits(&s, &f), Ok(()));
    f.architecture = tag("gnn");
    assert_eq!(fits(&s, &f).unwrap_err().len(), 1);
}

/// A family of names by a pattern: `*` only, the whole name; an exact entry goes before a pattern; a tag goes before both.
#[test]
fn a_pattern_in_our_file_says_what_a_whole_family_of_names_is() {
    let ours = OurFacts::from_yaml(
        "- {source: mlflow, name: \"*-lines-htr\", format: torch, task: order}\n\
         - {source: mlflow, name: \"alpha-lines-htr\", task: regions}\n\
         - {source: mlflow, name: \"*-hyphenation-*\", task: hyphenation, format: torch}\n\
         - {source: huggingface, name: \"*\", format: onnx}\n",
    )
    .unwrap();
    let of = |f: &Option<Fact>| f.as_ref().map(|f| (f.value.clone(), f.from));
    let fill = |name: &str, f: &mut ModelFacts| ours.fill("mlflow", name, "1", f);
    // a name of the family that nobody has named before
    let mut f = ModelFacts::default();
    fill("next-lines-htr", &mut f);
    assert_eq!(of(&f.format), Some(("torch".into(), Said::File)));
    assert_eq!(of(&f.task), Some(("order".into(), Said::File)));
    // the exact entry goes before the pattern, field by field: what it does not say is the pattern's
    let mut f = ModelFacts::default();
    fill("alpha-lines-htr", &mut f);
    assert_eq!(of(&f.task), Some(("regions".into(), Said::File)));
    assert_eq!(of(&f.format), Some(("torch".into(), Said::File)));
    // a tag of MLflow goes before both
    let mut f = ModelFacts {
        format: Fact::new("onnx", Said::Tag),
        ..Default::default()
    };
    fill("x-lines-htr", &mut f);
    assert_eq!(of(&f.format), Some(("onnx".into(), Said::Tag)));
    // `*` in the middle, and the whole name has to match
    for (name, yes) in [
        ("one-hyphenation-two", true),
        ("a-hyphenation-", true),
        ("hyphenation-x", false),
        ("a-hyphenation", false),
        ("xlines-htr-", false),
        ("-lines-htr", true),
        ("lines-htr", false),
    ] {
        let mut f = ModelFacts::default();
        fill(name, &mut f);
        let got = f.task.as_ref().map(|t| t.value.as_str());
        assert_eq!(got.is_some(), yes, "{name}: {got:?}");
    }
    // another source's models are none of this source's patterns
    let mut f = ModelFacts::default();
    ours.fill("folder", "x-lines-htr", "1", &mut f);
    assert_eq!(f.format, None);
    let mut f = ModelFacts::default();
    ours.fill("huggingface", "org/anything", "abc", &mut f);
    assert_eq!(of(&f.format), Some(("onnx".into(), Said::File)));
}
