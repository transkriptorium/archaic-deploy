//! What a publication may place by itself: one closed glue service, made from the function and the digest, and nothing else.
use archaic_deploy_core::*;
use serde_json::{Value, json};

const IMAGE: &str = "reg.test/archaic/glue-reading-vote@sha256:a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";

fn function(input: &str) -> GlueFunction {
    GlueFunction {
        name: "reading_vote".into(),
        version: "0.2.0".into(),
        fingerprint: format!("sha256:{}", "5f".repeat(32)),
        inputs: [("page".to_string(), input.to_string())].into(),
        optional: Default::default(),
        outputs: [("page".to_string(), "pool".to_string())].into(),
        params_schema: Value::Null,
    }
}

fn settings() -> GlueSettings {
    GlueSettings {
        registry_prefix: "reg.test/archaic".into(),
        images_from: vec!["https://gateway.example/".parse().unwrap()],
        max_services: 16,
        max_memory_mib: 24576,
    }
}

fn image(s: &str) -> ImageRef {
    ImageRef::try_new(s).unwrap()
}

#[test]
fn the_entry_is_made_of_the_function_and_the_digest_alone() {
    let (name, e) = glue_entry(&function("pool"), &image(IMAGE), &settings()).unwrap();
    assert_eq!(name.to_string(), "glue-reading-vote-0-2-0");
    assert_eq!(
        (e.gpu_memory_mib, e.replicas, e.closed),
        (0, 1, Some(Closed::Function))
    );
    assert!(e.mounts.is_empty() && e.env.is_empty() && e.args.is_empty());
    assert_eq!(e.function, Some(function("pool")));
    // one with images gets the one address they come from
    let (_, e) = glue_entry(&function("image"), &image(IMAGE), &settings()).unwrap();
    assert_eq!(e.closed, Some(Closed::ImageFunction));
    assert_eq!(
        e.env,
        [(
            "GLUE_IMAGES_FROM".to_string(),
            "https://gateway.example/".to_string()
        )]
        .into()
    );
}

#[test]
fn a_publication_that_does_not_fit_makes_no_entry() {
    let digest = IMAGE.split_once('@').unwrap().1;
    for bad in [
        "reg.test/archaic/glue-reading-vote:0.2.0".to_string(),
        format!("reg.test/archaic/glue-reading-vote:0.2.0@{digest}"),
        format!("elsewhere.test/archaic/glue-reading-vote@{digest}"),
        format!("reg.test/archaic/glue-other@{digest}"),
        format!("reg.test/archaic/x/glue-reading-vote@{digest}"),
        format!("reg.test/archaic-x/glue-reading-vote@{digest}"),
    ] {
        assert!(
            glue_entry(&function("pool"), &image(&bad), &settings()).is_err(),
            "{bad}"
        );
    }
    let with = |bend: fn(&mut GlueFunction)| {
        let mut f = function("pool");
        bend(&mut f);
        glue_entry(&f, &image(IMAGE), &settings()).is_err()
    };
    assert!(with(|f| f.name = "Reading".into()));
    assert!(with(|f| f.name = "a__b".into()));
    assert!(with(|f| f.version = "1".into()));
    assert!(with(|f| f.version = "1.0.0-rc".into()));
    assert!(with(|f| f.fingerprint = "sha256:5f".into()));
    assert!(with(
        |f| f.inputs = [("page".to_string(), "socket".to_string())].into()
    ));
    assert!(with(|f| f.optional = ["other".to_string()].into()));
    let mut names = function("pool");
    names.name = "builder".into();
    let own = image(&IMAGE.replace("reading-vote", "builder"));
    assert!(glue_entry(&names, &own, &settings()).is_err());
    // an image function without a place for images could never answer
    let nowhere = GlueSettings {
        images_from: vec![],
        ..settings()
    };
    assert!(glue_entry(&function("image"), &image(IMAGE), &nowhere).is_err());
}

/// A catalogue file can hold such an entry too, and then it must be the one that would be made.
#[test]
fn a_catalogue_has_a_function_only_under_its_own_name_and_closed() {
    let read = |name: &str, bend: Value| {
        let f = function("pool");
        let mut e =
            json!({"image": IMAGE, "gpu_memory_mib": 0, "closed": "function", "function": f});
        e.as_object_mut()
            .unwrap()
            .extend(bend.as_object().unwrap().clone());
        Catalogue::from_yaml(&json!({"services": {name: e}}).to_string())
            .map(drop)
            .map_err(|e| e.to_string())
    };
    let name = "glue-reading-vote-0-2-0";
    assert_eq!(read(name, json!({})), Ok(()));
    for (other, bend) in [
        ("glue-reading-vote-0-2-1", json!({})),
        ("reader", json!({})),
        (name, json!({"closed": null})),
        (name, json!({"closed": "image_function"})),
        (name, json!({"gpu_memory_mib": 100})),
        (name, json!({"args": ["--x"]})),
    ] {
        assert!(read(other, bend.clone()).is_err(), "{other} {bend}");
    }
}

/// The deployments after a plan: two others, and the new one.
fn after(e: &ServiceEntry) -> Vec<Deployment> {
    let one = |name: &str, service: &str, image: &str, port: u16, settings: Value| -> Deployment {
        serde_json::from_value(json!({"name": name, "service": service, "image": image, "settings": settings,
            "placement": {"host": "n1", "gpu": 0, "port": port, "bind": "127.0.0.1", "cpu_only": true}, "policy": "always_on"}))
        .unwrap()
    };
    let glue = |env: Value| json!({"gpu_memory_mib": 0, "closed": e.closed, "env": env});
    vec![
        one(
            "kraken-0",
            "kraken",
            "reg.test/archaic/deploy-kraken@sha256:00",
            8300,
            json!({"gpu_memory_mib": 0}),
        ),
        one(
            "glue-old-0-1-0-0",
            "glue-old-0-1-0",
            &IMAGE.replace("reading-vote", "old"),
            8301,
            glue(json!({})),
        ),
        one(
            "glue-reading-vote-0-2-0-0",
            "glue-reading-vote-0-2-0",
            IMAGE,
            8302,
            glue(json!(e.env)),
        ),
    ]
}

fn plan(items: Value) -> Plan {
    let items: Vec<Value> = items.as_array().unwrap().iter().map(|i| {
        json!({"name": i[0], "action": i[1], "host": "n1", "from": null, "to": null, "leases": null, "reason": ""})
    }).collect();
    serde_json::from_value(json!({"fleet": "f", "items": items, "budgets": [], "foreign": [], "warnings": [], "derived_hash": "", "live_hash": ""})).unwrap()
}

#[test]
fn a_glue_publication_can_only_add_its_own_closed_service() {
    let (name, e) = glue_entry(&function("pool"), &image(IMAGE), &settings()).unwrap();
    let new = "glue-reading-vote-0-2-0-0";
    let good = || {
        json!([
            ["kraken-0", "keep"],
            ["glue-old-0-1-0-0", "keep"],
            [new, "create"]
        ])
    };
    let ask = |items: Value, all: &[Deployment], s: &GlueSettings| {
        only_this(&plan(items), &name, &e, all, s)
    };
    let all = after(&e);
    assert_eq!(ask(good(), &all, &settings()), Ok(()));

    // anything beside it
    for items in [
        json!([["kraken-0", "keep"]]),
        json!([[new, "update"]]),
        json!([[new, "adopt"]]),
        json!([[new, "create"], ["kraken-0", "update"]]),
        json!([[new, "create"], ["kraken-0", "delete"]]),
        json!([[new, "create"], ["kraken-0", "move"]]),
        json!([[new, "create"], ["glue-old-0-1-0-0", "delete"]]),
        json!([[new, "create"], ["glue-other-0-1-0-0", "create"]]),
        json!([[new, "create"], [new, "create"]]),
    ] {
        assert!(ask(items.clone(), &all, &settings()).is_err(), "{items}");
    }

    // it, but bent
    type Bend = fn(&mut Deployment);
    let bends: [(&str, Bend); 8] = [
        ("a mount", |d| {
            service(d).mounts.push(
                serde_json::from_value(json!({"host_path": "/etc", "container_path": "/etc"}))
                    .unwrap(),
            )
        }),
        ("an argument", |d| service(d).args.push("--x".into())),
        ("a variable", |d| {
            drop(service(d).env.insert("A".into(), "b".into()))
        }),
        ("no walls", |d| service(d).closed = None),
        ("the walls of the builder", |d| {
            service(d).closed = Some(Closed::Builder)
        }),
        ("a card", |d| service(d).gpu_memory_mib = 1),
        ("another image", |d| {
            d.image = ImageRef::try_new(IMAGE.replace("a143", "b143")).unwrap()
        }),
        ("another service", |d| d.service = "kraken".parse().unwrap()),
    ];
    for (what, bend) in bends {
        let mut all = after(&e);
        bend(&mut all[2]);
        assert!(ask(good(), &all, &settings()).is_err(), "{what}");
    }

    // what the machine may take by itself, the other functions on it counted
    let few = GlueSettings {
        max_services: 1,
        ..settings()
    };
    assert!(
        ask(good(), &all, &few)
            .unwrap_err()
            .to_string()
            .contains("1 glue")
    );
    let small = GlueSettings {
        max_memory_mib: 4607,
        ..settings()
    };
    assert!(
        ask(good(), &all, &small)
            .unwrap_err()
            .to_string()
            .contains("MiB")
    );
    let enough = GlueSettings {
        max_services: 2,
        max_memory_mib: 4608,
        ..settings()
    };
    assert_eq!(ask(good(), &all, &enough), Ok(()));
    // those of another machine don't count
    let mut apart = after(&e);
    apart[1].placement.host = HostName::try_new("n2").unwrap();
    assert_eq!(ask(good(), &apart, &few), Ok(()));
}

fn service(d: &mut Deployment) -> &mut ServiceSettings {
    match &mut d.settings {
        Settings::Service(s) => s,
        Settings::Vllm(_) => unreachable!(),
    }
}

/// What `glue publisher` of archaic-recipes writes (its tests/golden/catalogue.yaml), read here and made here.
#[test]
fn the_publishers_own_entry_is_the_one_that_is_made() {
    let c = Catalogue::from_yaml(include_str!("fixtures/glue-entry.yaml")).unwrap();
    let (name, e) = c.services.first_key_value().unwrap();
    let s = GlueSettings {
        registry_prefix: "registry.example/archaic".into(),
        ..settings()
    };
    let made = glue_entry(e.function.as_ref().unwrap(), &e.image, &s).unwrap();
    assert_eq!((name, e), (&made.0, &made.1));
}
