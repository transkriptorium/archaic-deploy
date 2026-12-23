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

fn one(
    name: &str,
    service: &str,
    image: &str,
    port: u16,
    settings: Value,
    policy: Value,
) -> Deployment {
    serde_json::from_value(json!({"name": name, "service": service, "image": image, "settings": settings,
        "placement": {"host": "n1", "gpu": 0, "port": port, "bind": "127.0.0.1", "cpu_only": true}, "policy": policy}))
    .unwrap()
}

const NEW: &str = "glue-reading-vote-0-2-0-0";

/// Everything a publication's gate looks at. As it stands here, it passes.
#[derive(Clone)]
struct Case {
    f: GlueFunction,
    image: String,
    s: GlueSettings,
    catalogue: Catalogue,
    before: Vec<Deployment>,
    after: Vec<Deployment>,
    plan: Value,
}

impl Case {
    fn good() -> Self {
        let glue = json!({"gpu_memory_mib": 0, "closed": "function"});
        let on_demand = json!({"kind": "on_demand", "idle_stop_minutes": 30});
        let kraken = "reg.test/archaic/deploy-kraken@sha256:00";
        let before = vec![
            one(
                "kraken-0",
                "kraken",
                kraken,
                8300,
                json!({"gpu_memory_mib": 0}),
                json!("always_on"),
            ),
            one(
                "glue-old-0-1-0-0",
                "glue-old-0-1-0",
                &IMAGE.replace("reading-vote", "old"),
                8301,
                glue.clone(),
                on_demand.clone(),
            ),
        ];
        let mut after = before.clone();
        after.push(one(
            NEW,
            "glue-reading-vote-0-2-0",
            IMAGE,
            8302,
            glue,
            on_demand,
        ));
        let item = |name: &str, action: &str, to: &Deployment| json!({"name": name, "action": action, "host": "n1", "from": null, "to": to.placement, "leases": null, "reason": ""});
        let items = json!([
            item("kraken-0", "keep", &after[0]),
            item("glue-old-0-1-0-0", "keep", &after[1]),
            item(NEW, "create", &after[2]),
        ]);
        let plan = json!({"fleet": "f", "items": items, "budgets": [], "foreign": [], "warnings": [], "derived_hash": "", "live_hash": ""});
        Case {
            f: function("pool"),
            image: IMAGE.into(),
            s: settings(),
            catalogue: Catalogue {
                vllm: Default::default(),
                services: Default::default(),
            },
            before,
            after,
            plan,
        }
    }

    fn ask(&self) -> Result<(), String> {
        let plan: Plan = serde_json::from_value(self.plan.clone()).unwrap();
        let p = Publication {
            function: &self.f,
            image: &image(&self.image),
            settings: &self.s,
            catalogue: &self.catalogue,
        };
        p.only_this(&plan, &self.before, &self.after)
            .map_err(|e| e.to_string())
    }

    fn with(bend: impl FnOnce(&mut Self)) -> Result<(), String> {
        let mut c = Self::good();
        bend(&mut c);
        c.ask()
    }
}

#[test]
fn a_publication_adds_its_own_closed_service() {
    assert_eq!(Case::good().ask(), Ok(()));
    // the order of a list says nothing
    assert_eq!(Case::with(|c| c.after.reverse()), Ok(()));
}

/// Whatever else the plan leads to, the node would do it too: it is sent the whole list. `after` is what was there, and this one.
#[test]
fn everything_else_stays_as_the_control_told_it_before() {
    type Bend = fn(&mut Case);
    let bends: Vec<(&str, Bend)> = vec![
        // "keep" compares containers, and a changed policy stops one
        ("another policy", |c| {
            c.after[0].policy =
                serde_json::from_value(json!({"kind": "on_demand", "idle_stop_minutes": 1}))
                    .unwrap()
        }),
        ("another image", |c| {
            c.after[0].image = image("reg.test/archaic/deploy-kraken@sha256:11")
        }),
        ("another port", |c| {
            c.after[0].placement.port = Port::try_new(8400).unwrap()
        }),
        ("another machine", |c| {
            c.after[0].placement.host = HostName::try_new("n2").unwrap()
        }),
        ("an argument", |c| {
            service(&mut c.after[0]).args.push("--x".into())
        }),
        ("another function without its walls", |c| {
            service(&mut c.after[1]).closed = None
        }),
        ("one is missing", |c| drop(c.after.remove(0))),
        ("one more", |c| {
            let mut d = c.after[0].clone();
            d.name = DeploymentName::try_new("kraken-1").unwrap();
            c.after.push(d);
        }),
        ("the same name twice", |c| {
            let mut d = c.after[2].clone();
            service(&mut d).closed = None;
            c.after.push(d);
        }),
        ("it was there before", |c| c.before.push(c.after[2].clone())),
    ];
    for (what, bend) in bends {
        assert!(Case::with(bend).is_err(), "{what}");
    }
}

#[test]
fn the_new_one_is_what_the_function_and_the_digest_make() {
    type Bend = fn(&mut Case);
    let bends: Vec<(&str, Bend)> = vec![
        ("a mount", |c| {
            service(&mut c.after[2]).mounts.push(
                serde_json::from_value(json!({"host_path": "/etc", "container_path": "/etc"}))
                    .unwrap(),
            )
        }),
        ("an argument", |c| {
            service(&mut c.after[2]).args.push("--x".into())
        }),
        ("a variable", |c| {
            drop(
                service(&mut c.after[2])
                    .env
                    .insert("LD_PRELOAD".into(), "x".into()),
            )
        }),
        ("no walls", |c| service(&mut c.after[2]).closed = None),
        ("the walls of the builder", |c| {
            service(&mut c.after[2]).closed = Some(Closed::Builder)
        }),
        ("the walls of the publisher", |c| {
            service(&mut c.after[2]).closed = Some(Closed::Publisher)
        }),
        ("those with a way out", |c| {
            service(&mut c.after[2]).closed = Some(Closed::ImageFunction)
        }),
        ("a card", |c| service(&mut c.after[2]).gpu_memory_mib = 1),
        ("a model", |c| {
            service(&mut c.after[2]).model = Some(ModelId::try_new("m").unwrap())
        }),
        ("another image", |c| {
            c.after[2].image = image(&IMAGE.replace("a143", "b143"))
        }),
        ("another registry", |c| {
            c.image = IMAGE.replace("reg.test", "else.test")
        }),
        ("another service", |c| {
            c.after[2].service = "kraken".parse().unwrap()
        }),
        ("always on", |c| {
            c.after[2].policy = serde_json::from_value(json!("always_on")).unwrap()
        }),
        ("open to its network", |c| {
            c.after[2].placement.bind = BindAddr::new("10.0.0.5".parse().unwrap()).unwrap()
        }),
        // until a function gets its images without a way out of its network, an administrator publishes it
        ("a function with images", |c| c.f = function("image")),
        ("a port without end", |c| {
            c.f.inputs = [("p".repeat(100), "pool".into())].into()
        }),
        ("a hundred ports", |c| {
            c.f.inputs = (0..100).map(|n| (format!("p{n}"), "pool".into())).collect()
        }),
        ("a schema without end", |c| {
            c.f.params_schema = json!("x".repeat(1 << 20))
        }),
        ("a digest in capitals", |c| {
            c.image = IMAGE.replace("a143c7", "A143C7");
            c.after[2].image = image(&c.image);
        }),
        ("a fingerprint in capitals", |c| {
            c.f.fingerprint = format!("sha256:{}", "5F".repeat(32))
        }),
    ];
    for (what, bend) in bends {
        assert!(Case::with(bend).is_err(), "{what}");
    }
}

#[test]
fn the_plan_does_what_the_list_says() {
    let item = |n: usize, k: &'static str, v: Value| move |c: &mut Case| c.plan["items"][n][k] = v;
    for (what, bend) in [
        ("an update beside it", item(0, "action", json!("update"))),
        ("a move beside it", item(0, "action", json!("move"))),
        ("a stop beside it", item(0, "action", json!("delete"))),
        (
            "one that runs always and is made",
            item(0, "action", json!("create")),
        ),
        ("an update", item(2, "action", json!("update"))),
        ("an adoption", item(2, "action", json!("adopt"))),
        ("nothing", item(2, "action", json!("keep"))),
        ("another machine", item(2, "host", json!("n2"))),
        ("no place", item(2, "to", Value::Null)),
        (
            "the place of another",
            item(
                2,
                "to",
                json!({"host": "n1", "gpu": 0, "port": 8300, "bind": "127.0.0.1", "cpu_only": true}),
            ),
        ),
        (
            "a container that is there",
            item(2, "container", json!("abc")),
        ),
        ("a name nobody has", item(0, "name", json!("other-0"))),
    ] {
        assert!(Case::with(bend).is_err(), "{what}");
    }
    assert!(Case::with(|c| c.plan["warnings"] = json!(["something"])).is_err());
    let budget = |after: u64| json!([{"host": "n1", "gpu": 0, "total_mib": 1000, "before_mib": 10, "after_mib": after}]);
    assert_eq!(Case::with(|c| c.plan["budgets"] = budget(10)), Ok(()));
    assert!(Case::with(|c| c.plan["budgets"] = budget(20)).is_err());
    // the same twice, and none for it
    assert!(
        Case::with(|c| {
            let i = c.plan["items"][2].clone();
            c.plan["items"].as_array_mut().unwrap().push(i);
        })
        .is_err()
    );
    assert!(Case::with(|c| drop(c.plan["items"].as_array_mut().unwrap().pop())).is_err());
    // one that sleeps has no container, so every plan "makes" it: unchanged, it stays asleep and is no change
    assert_eq!(Case::with(item(1, "action", json!("create"))), Ok(()));
}

/// A recipe names `reading_vote@0.2.0` and must always get the same code.
#[test]
fn a_version_never_changes() {
    let known = |bend: fn(&mut ServiceEntry)| {
        Case::with(|c| {
            let (name, mut e) = glue_entry(&c.f, &image(&c.image), &c.s).unwrap();
            bend(&mut e);
            c.catalogue.services.insert(name, e);
        })
    };
    // published before, and not running anywhere
    assert_eq!(known(|_| {}), Ok(()));
    assert!(known(|e| e.image = image(&IMAGE.replace("a143", "b143"))).is_err());
    assert!(
        known(|e| e.function.as_mut().unwrap().fingerprint = format!("sha256:{}", "6e".repeat(32)))
            .is_err()
    );
    assert!(known(|e| e.function = None).is_err());
}

#[test]
fn a_machine_takes_so_many_functions_by_itself() {
    let small = |c: &mut Case, n, mib| (c.s.max_services, c.s.max_memory_mib) = (n, mib);
    assert!(
        Case::with(|c| small(c, 1, 24576))
            .unwrap_err()
            .contains("1 glue")
    );
    assert!(
        Case::with(|c| small(c, 16, 4607))
            .unwrap_err()
            .contains("MiB")
    );
    assert_eq!(Case::with(|c| small(c, 2, 4608)), Ok(()));
    // those of another machine don't count
    assert_eq!(
        Case::with(|c| {
            small(c, 1, 2304);
            for all in [&mut c.before, &mut c.after] {
                all[1].placement.host = HostName::try_new("n2").unwrap();
            }
            c.plan["items"][1]["host"] = json!("n2");
            c.plan["items"][1]["to"]["host"] = json!("n2");
        }),
        Ok(())
    );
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

/// A change is never a publication: not one that starts beside the old container, and not one that stops it first.
#[test]
fn no_change_of_a_service_passes_beside_or_first() {
    let whys = [
        Value::Null,
        json!({"why": "same_port"}),
        json!({"why": "no_room", "missing_mib": 1}),
        json!({"why": "asked"}),
    ];
    for why in whys {
        for n in [0, 1, 2] {
            let r = Case::with(|c| {
                let i = &mut c.plan["items"][n];
                i["action"] = json!("update");
                i["container"] = json!("c-old");
                i["from"] = i["to"].clone();
                i["from"]["port"] = json!(8399);
                if !why.is_null() {
                    i["interrupts"] = why.clone();
                }
                let read: PlanItem = serde_json::from_value(i.clone()).unwrap();
                assert_eq!(read.beside(), why.is_null());
            });
            let e = r.unwrap_err();
            assert!(e.contains("something else"), "{n} {why}: {e}");
        }
    }
    // and none that clears an old container of a service that stays
    let r = Case::with(|c| {
        let mut i = c.plan["items"][0].clone();
        i["action"] = json!("delete");
        i["container"] = json!("c-old");
        c.plan["items"].as_array_mut().unwrap().push(i);
    });
    assert!(r.is_err());
}
