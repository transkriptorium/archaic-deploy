//! What a publication may place by itself: one closed glue service, made from the function and the digest, and nothing else.
use std::collections::BTreeSet;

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
        machines: ["n1", "n2"].map(|m| HostName::try_new(m).unwrap()).into(),
        max_services: 16,
        max_memory_mib: 36864,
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
    let (_, e) = glue_entry(&function("image"), &image(IMAGE), &settings()).unwrap();
    assert_eq!((e.closed, e.env.len()), (Some(Closed::ImageFunction), 0));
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
const KRAKEN: &str = "reg.test/archaic/deploy-kraken@sha256:00";

fn glue(name: &str, port: u16) -> Deployment {
    let service = name.rsplit_once('-').unwrap().0;
    let settings = json!({"gpu_memory_mib": 0, "closed": "function"});
    let policy = json!({"kind": "on_demand", "idle_stop_minutes": 30});
    one(
        name,
        service,
        &IMAGE.replace("reading-vote", "old"),
        port,
        settings,
        policy,
    )
}

/// A machine `n1` for functions, a second one `n2`, and `gpu` with a card and the models.
struct Case {
    f: GlueFunction,
    image: String,
    s: GlueSettings,
    catalogue: Catalogue,
    fleet: FleetFile,
    told: Vec<Deployment>,
    live: Vec<Live>,
    answering: BTreeSet<HostName>,
}

impl Case {
    fn new() -> Self {
        let host = |gpus: Value| json!({"kind": "node", "gpus": gpus, "bind": "127.0.0.1", "ports": {"from": 8300, "to": 8320}});
        let fleet = json!({"fleet": "f", "hosts": {"n1": host(json!([])), "n2": host(json!([])), "gpu": host(json!([{"index": 0, "total_mib": 48000}]))}});
        Case {
            f: function("pool"),
            image: IMAGE.into(),
            s: settings(),
            catalogue: Catalogue {
                vllm: Default::default(),
                services: Default::default(),
            },
            fleet: FleetFile::from_yaml(&fleet.to_string()).unwrap(),
            told: vec![one(
                "kraken-0",
                "kraken",
                KRAKEN,
                8300,
                json!({"gpu_memory_mib": 0}),
                json!("always_on"),
            )],
            live: vec![],
            answering: ["n1", "n2", "gpu"]
                .map(|m| HostName::try_new(m).unwrap())
                .into(),
        }
    }

    fn place(&self) -> Result<Addition, String> {
        let p = Publication {
            function: &self.f,
            image: &image(&self.image),
            settings: &self.s,
            catalogue: &self.catalogue,
            fleet: &self.fleet,
            answering: &self.answering,
        };
        p.place(&self.record(), &self.live)
            .map_err(|e| e.to_string())
    }

    fn record(&self) -> Told {
        let of = |h: &HostName| {
            let all = self.told.iter().filter(|d| d.placement.host == *h);
            Some(all.cloned().collect())
        };
        Told::read(&self.fleet, of).unwrap()
    }

    fn with(bend: impl FnOnce(&mut Self)) -> Result<(String, u16), String> {
        let mut c = Self::new();
        bend(&mut c);
        c.place().map(|a| {
            (
                a.deployment().placement.host.to_string(),
                a.deployment().placement.port.into_inner(),
            )
        })
    }
}

fn at(host: &str, port: u16) -> Result<(String, u16), String> {
    Ok((host.into(), port))
}

fn container(name: &str, host: &str, port: u16, fleet: Option<&str>, state: Value) -> Live {
    serde_json::from_value(json!({"host": host, "id": "c", "deployment": name, "state": state, "spec_hash": null, "fleet": fleet, "image": "i", "port": port})).unwrap()
}

/// Everything of the new service is written down here: a field that is added to a deployment one day has to be thought of.
#[test]
fn a_publication_gives_its_own_closed_service_and_nothing_else() {
    let a = Case::new().place().unwrap();
    let wanted: Deployment = serde_json::from_value(json!({
        "name": NEW, "service": "glue-reading-vote-0-2-0", "image": IMAGE,
        "settings": {"gpu_memory_mib": 0, "args": [], "env": {}, "mounts": [], "model": null, "closed": "function"},
        "placement": {"host": "n1", "gpu": 0, "port": 8301, "bind": "127.0.0.1", "cpu_only": true},
        "policy": {"kind": "on_demand", "idle_stop_minutes": 30},
    })).unwrap();
    assert_eq!(a.deployment(), &wanted);
    let i = a.item();
    assert_eq!(
        (&i.name, i.action, &i.host, &i.to),
        (
            &wanted.name,
            Action::Create,
            &wanted.placement.host,
            &Some(wanted.placement.clone())
        )
    );
    assert!(i.from.is_none() && i.container.is_none() && i.leases.is_none());
    // one with images has more memory, and no way out either
    let mut c = Case::new();
    c.f = function("image");
    let Settings::Service(s) = c.place().unwrap().deployment().settings.clone() else {
        panic!()
    };
    assert_eq!(s.closed, Some(Closed::ImageFunction));
    assert!(s.env.is_empty() && !Closed::ImageFunction.walls().way_out);
}

/// The reader's situations in which honest publications were refused, because a general plan said something of somebody else.
#[test]
fn a_call_on_another_service_is_no_reason() {
    // leases, dead services and nodes that are down were warnings of a plan. Here none of them is asked
    let dead = json!({"Exited": {"code": 1}});
    assert_eq!(
        Case::with(|c| c
            .live
            .push(container("kraken-0", "n1", 8300, Some("f"), dead))),
        at("n1", 8301)
    );
}

#[test]
fn a_sleeping_function_behind_it_in_the_alphabet_keeps_its_port() {
    assert_eq!(
        Case::with(|c| c.told.push(glue("glue-zz-0-1-0-0", 8301))),
        at("n1", 8302)
    );
}

#[test]
fn a_sleeping_function_before_it_in_the_alphabet_keeps_its_port() {
    assert_eq!(
        Case::with(|c| c.told.push(glue("glue-aa-0-1-0-0", 8301))),
        at("n1", 8302)
    );
}

#[test]
fn a_new_version_beside_the_old_one_is_placed() {
    assert_eq!(
        Case::with(|c| c.told.push(glue("glue-reading-vote-0-1-0-0", 8301))),
        at("n1", 8302)
    );
}

#[test]
fn a_machine_that_is_down_has_nothing_to_do_with_it() {
    // no container of the other machine is known, and its services are
    assert_eq!(
        Case::with(|c| {
            let mut d = glue("glue-zz-0-1-0-0", 8301);
            d.placement.host = HostName::try_new("n2").unwrap();
            c.told.push(d);
        }),
        at("n1", 8301)
    );
}

#[test]
fn a_port_or_name_that_somebody_has_is_not_taken() {
    let running = || json!("Running");
    // another program's container, one of another fleet, and one that is not told and still runs
    for fleet in [None, Some("other"), Some("f")] {
        assert_eq!(
            Case::with(|c| c.live.push(container("x", "n1", 8301, fleet, running()))),
            at("n1", 8302)
        );
        let e =
            Case::with(|c| c.live.push(container(NEW, "n2", 8399, fleet, running()))).unwrap_err();
        assert!(e.contains("has the name"), "{e}");
    }
    // the port of another machine's container is free here, and a pinned one is not
    assert_eq!(
        Case::with(|c| c.live.push(container("x", "n2", 8301, None, running()))),
        at("n1", 8301)
    );
    let pin = json!({"service": "layout", "host": "n1", "port": 8301});
    assert_eq!(
        Case::with(|c| c.fleet.pins.push(serde_json::from_value(pin).unwrap())),
        at("n1", 8302)
    );
    let full = Case::with(|c| {
        c.s.machines.truncate(1);
        c.live = (8300..=8320)
            .map(|p| container("x", "n1", p, None, running()))
            .collect();
    });
    assert!(full.unwrap_err().contains("no free port"));
    assert!(
        Case::with(|c| c.told.push(glue(NEW, 8301)))
            .unwrap_err()
            .contains("is there already")
    );
}

#[test]
fn functions_go_only_where_the_settings_say() {
    let e = Case::with(|c| c.s.machines.clear()).unwrap_err();
    assert!(e.contains("no machine is set"), "{e}");
    let only = |c: &mut Case, m: &str| c.s.machines = vec![HostName::try_new(m).unwrap()];
    let e = Case::with(|c| only(c, "elsewhere")).unwrap_err();
    assert!(e.contains("not in the fleet"), "{e}");
    // the one with the models is taken when it is named, and never by itself
    assert_eq!(Case::with(|c| only(c, "gpu")), at("gpu", 8300));
    let host = |c: &mut Case, bend: fn(&mut FleetHost)| {
        bend(
            c.fleet
                .hosts
                .values_mut()
                .find(|h| h.gpus.is_empty())
                .unwrap(),
        )
    };
    assert_eq!(
        Case::with(|c| host(c, |h| h.draining = true)),
        at("n2", 8300)
    );
    assert_eq!(
        Case::with(|c| host(c, |h| h.spec = HostSpec::Local)),
        at("n2", 8300)
    );
    assert_eq!(
        Case::with(|c| host(c, |h| h.bind =
            BindAddr::new("10.0.0.5".parse().unwrap()).unwrap())),
        at("n2", 8300)
    );
}

#[test]
fn a_full_machine_sends_it_to_the_next_one() {
    let fill = |c: &mut Case, n: u16| {
        c.told
            .extend((1..=n).map(|i| glue(&format!("glue-x{i}-0-1-0-0"), 8300 + i)))
    };
    // the two limits agree: the sixteenth fits, the seventeenth doesn't
    assert_eq!(Case::with(|c| fill(c, 15)), at("n1", 8316));
    assert_eq!(Case::with(|c| fill(c, 16)), at("n2", 8300));
    let e = Case::with(|c| {
        fill(c, 16);
        c.s.machines.truncate(1);
    })
    .unwrap_err();
    assert!(e.contains("16 functions"), "{e}");
    // less memory than places
    let small = |c: &mut Case| c.s.max_memory_mib = 4608;
    assert_eq!(
        Case::with(|c| {
            small(c);
            fill(c, 1);
        }),
        at("n1", 8302)
    );
    assert_eq!(
        Case::with(|c| {
            small(c);
            fill(c, 2);
        }),
        at("n2", 8300)
    );
    // the builder and the publisher are no functions
    assert_eq!(
        Case::with(|c| {
            c.s.max_services = 1;
            let settings = json!({"gpu_memory_mib": 0, "closed": "publisher"});
            c.told.push(one(
                "glue-publisher-0",
                "glue-publisher",
                &IMAGE.replace("reading-vote", "publisher"),
                8301,
                settings,
                json!("always_on"),
            ));
        }),
        at("n1", 8302)
    );
}

/// The apply has one slot, so the second one is placed after the first is in the record. Were both placed on the same record, the second is not sent.
#[test]
fn two_at_once_do_not_both_get_the_last_place() {
    let second = |told: &[Deployment]| {
        let mut c = Case::new();
        c.f.version = "0.3.0".into();
        c.told = told.into();
        c
    };
    let c = Case::new();
    let first = c.place().unwrap();
    let stale = second(&c.told).place().unwrap();
    let (host, set) = first.join(&c.record(), &c.fleet).unwrap();
    assert_eq!((host.to_string().as_str(), &set[..1]), ("n1", &c.told[..]));
    assert_eq!(set.len(), 2);
    let mut c = second(&set);
    let e = stale.join(&c.record(), &c.fleet).unwrap_err().to_string();
    assert!(e.contains("changed meanwhile") && e.contains("8301"), "{e}");
    // in turn: the next port, and the limit counts the first one
    let at = |c: &Case| c.place().unwrap().deployment().placement.clone();
    assert_eq!(at(&c).port.into_inner(), 8302);
    c.s.max_services = 1;
    assert_eq!(at(&c).host.to_string(), "n2");
}

/// Placed when there was room, at a port that is still free: the count is made again, and so is what the machine may take.
#[test]
fn a_place_from_before_is_not_joined_when_the_room_is_gone() {
    let joined = |bend: &dyn Fn(&mut Case)| {
        let mut c = Case::new();
        let early = c.place().unwrap();
        bend(&mut c);
        let j = early.join(&c.record(), &c.fleet);
        j.map(drop).map_err(|e| e.to_string())
    };
    let fill = |c: &mut Case, n: u16| {
        let new = (2..n + 2).map(|i| glue(&format!("glue-x{i}-0-1-0-0"), 8300 + i));
        c.told.extend(new)
    };
    assert_eq!(joined(&|c| fill(c, 15)), Ok(()));
    let e = joined(&|c| fill(c, 16)).unwrap_err();
    assert!(e.contains("16 functions"), "{e}");
    let drain = |c: &mut Case| c.fleet.hosts.values_mut().for_each(|h| h.draining = true);
    assert!(joined(&drain).unwrap_err().contains("nothing new"));
}

/// Only the machine that gets it is told, and of the others nothing is said.
#[test]
fn only_its_own_machine_is_told() {
    let mut c = Case::new();
    let mut far = glue("glue-far-0-1-0-0", 8305);
    far.placement.host = HostName::try_new("n2").unwrap();
    c.told.push(far);
    let (host, set) = c.place().unwrap().join(&c.record(), &c.fleet).unwrap();
    assert_eq!(host.to_string(), "n1");
    let names: Vec<_> = set.iter().map(|d| d.name.to_string()).collect();
    assert_eq!(names, ["kraken-0", NEW]);
}

#[test]
fn a_record_that_is_not_whole_is_none() {
    let c = Case::new();
    let e = Told::read(&c.fleet, |_| None).unwrap_err().to_string();
    assert!(e.contains("no record"), "{e}");
    let but = |h: &HostName| (h.to_string() != "n2").then(Vec::new);
    let e = Told::read(&c.fleet, but).unwrap_err().to_string();
    assert!(e.contains("n2"), "{e}");
    // a fleet that lists nothing gives no empty record
    let mut nobody = c.fleet.clone();
    nobody.hosts.clear();
    assert!(Told::read(&nobody, |_| Some(vec![])).is_err());
    // one name twice: which of the two is it?
    let twice = |h: &HostName| match h.to_string().as_str() {
        "n1" => Some(vec![glue(NEW, 8301), glue(NEW, 8302)]),
        _ => Some(vec![]),
    };
    let e = Told::read(&c.fleet, twice).unwrap_err().to_string();
    assert!(e.contains("twice"), "{e}");
    // everything told to everybody is no record of each
    let all = |_: &HostName| Some(c.told.clone());
    let e = Told::read(&c.fleet, all).unwrap_err().to_string();
    assert!(e.contains("which is on n1"), "{e}");
}

/// Read for a fleet that did not have the machine yet: what it runs is not in the record, and would be taken from it.
#[test]
fn a_record_from_before_the_machine_came_is_not_joined() {
    let mut c = Case::new();
    let early = c.place().unwrap();
    let n1 = HostName::try_new("n1").unwrap();
    let mut before = c.fleet.clone();
    before.hosts.remove(&n1);
    let old = Told::read(&before, |_| Some(vec![])).unwrap();
    let e = early.clone().join(&old, &c.fleet).unwrap_err().to_string();
    assert!(e.contains("n1") && e.contains("no record"), "{e}");
    // and its ports are others by now
    c.fleet.hosts.get_mut(&n1).unwrap().ports.from = Port::try_new(8310).unwrap();
    let e = early.join(&c.record(), &c.fleet).unwrap_err().to_string();
    assert!(e.contains("8301"), "{e}");
}

#[test]
fn a_silent_or_old_machine_is_passed_over() {
    let gone = |c: &mut Case, m: &str| assert!(c.answering.remove(&HostName::try_new(m).unwrap()));
    assert_eq!(Case::with(|c| gone(c, "n1")), at("n2", 8300));
    let e = Case::with(|c| c.answering.clear()).unwrap_err();
    assert!(
        e.contains("n1: it does not answer") && e.contains("n2: it"),
        "{e}"
    );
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
    assert_eq!(known(|_| {}), at("n1", 8301));
    let bends: [fn(&mut ServiceEntry); 3] = [
        |e| e.image = image(&IMAGE.replace("a143", "b143")),
        |e| e.function.as_mut().unwrap().fingerprint = format!("sha256:{}", "6e".repeat(32)),
        |e| e.function = None,
    ];
    for bend in bends {
        assert!(known(bend).unwrap_err().contains("is something else"));
    }
}

#[test]
fn nothing_without_end_and_nothing_a_node_would_refuse() {
    type Bend = fn(&mut Case);
    let bends: Vec<(&str, Bend)> = vec![
        ("another registry", |c| {
            c.image = IMAGE.replace("reg.test", "else.test")
        }),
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
            c.image = IMAGE.replace("a143c7", "A143C7")
        }),
        ("a fingerprint in capitals", |c| {
            c.f.fingerprint = format!("sha256:{}", "5F".repeat(32))
        }),
    ];
    for (what, bend) in bends {
        assert!(Case::with(bend).is_err(), "{what}");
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

/// The settings as a file has them: what is not said has figures that agree.
#[test]
fn the_defaults_agree() {
    let s: GlueSettings =
        serde_json::from_value(json!({"registry_prefix": "reg.test/archaic"})).unwrap();
    assert!(s.machines.is_empty());
    assert_eq!(
        s.max_services * Closed::Function.walls().memory_mib,
        s.max_memory_mib
    );
}

/// No recipe needs it, and it stays: `functions_told` makes its need out of what the machines were told.
#[test]
fn a_function_that_was_told_stays() {
    let c = Catalogue::from_yaml(include_str!("fixtures/glue-entry.yaml")).unwrap();
    let service = c.services.keys().next().unwrap().to_string();
    let name = |n: String| DeploymentName::try_new(n).unwrap();
    let told = [
        name(format!("{service}-0")),
        name("pero-0".into()),
        name("glue-gone-1-0-0-0".into()),
        name(format!("{service}-1")),
    ];
    let (stay, missing) = functions_told(&told, &c);
    assert_eq!(stay.services.keys().collect::<Vec<_>>(), [&service]);
    // without its entry nobody can say what it is; a second one of a service that is there is no such case
    assert_eq!(missing, [told[2].clone()]);
    assert_eq!(c.function(&told[0]).unwrap().to_string(), service);
    assert!(c.function(&told[1]).is_none());
}

/// In a plan of a machine on which it runs, and that no recipe asks for it.
#[test]
fn a_plan_keeps_a_function_that_runs() {
    let c = Catalogue::from_yaml(
        &include_str!("fixtures/glue-entry.yaml").replace("registry.example", "reg.test"),
    )
    .unwrap();
    let service = c.services.keys().next().unwrap().to_string();
    let f = FleetFile::from_yaml(
        "fleet: f\nhosts:\n  n1:\n    kind: node\n    gpus: []\n    bind: 127.0.0.1\n    ports: {from: 8300, to: 8310}\n    mount_roots: []\n",
    )
    .unwrap();
    let need = RecipeReqs {
        recipe: "r".into(),
        models: Default::default(),
        service_models: Default::default(),
        services: [(service.clone(), ServiceReq { concurrency: 1 })].into(),
    };
    let (_, placed, ..) = derive_placed_each(&[need], &c, &f, &[]).unwrap();
    let d = &placed.deployments[0];
    let s = container_spec(d, Some("f")).unwrap();
    let live = Live {
        host: d.placement.host.clone(),
        id: ContainerId("c".into()),
        deployment: d.name.clone(),
        name: s.name.clone(),
        state: ContainerState::Running,
        spec_hash: s.labels.get(LABEL_SPEC_HASH).cloned(),
        fleet: Some("f".into()),
        image: s.image.clone(),
        port: Some(d.placement.port.into_inner()),
    };
    let (_, placed, refused, missing) =
        derive_placed_each(&[], &c, &f, std::slice::from_ref(&live)).unwrap();
    assert!(refused.is_empty() && missing.is_empty());
    let plan = make_plan(
        "f",
        &placed,
        std::slice::from_ref(&live),
        None,
        &Default::default(),
    )
    .unwrap();
    let of: Vec<_> = plan
        .items
        .iter()
        .map(|i| (i.name.to_string(), i.action))
        .collect();
    assert_eq!(of, [(format!("{service}-0"), Action::Keep)]);
    // somebody empties the catalogue: that is no order to take it away
    let empty = Catalogue::from_yaml("{}").unwrap();
    let (_, placed, refused, missing) =
        derive_placed_each(&[], &empty, &f, std::slice::from_ref(&live)).unwrap();
    assert!(placed.deployments.is_empty() && refused.is_empty());
    let mut plan = make_plan(
        "f",
        &placed,
        std::slice::from_ref(&live),
        None,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(plan.items[0].action, Action::Delete);
    plan.without_entry(missing);
    assert!(plan.items.is_empty(), "{:?}", plan.items);
    assert_eq!(plan.without_entry, std::slice::from_ref(&live.deployment));
    // of another fleet it is nobody's here
    let theirs = Live {
        fleet: Some("g".into()),
        ..live
    };
    let (_, placed, ..) = derive_placed_each(&[], &c, &f, &[theirs]).unwrap();
    assert!(placed.deployments.is_empty());
}

/// There is no plan at all as no port is free, and what a refused recipe needs has one: whoever reads the error must know of it.
#[test]
fn no_place_beside_a_refused_recipe_names_it() {
    let c = Catalogue::from_yaml(
        &include_str!("fixtures/glue-entry.yaml").replace("registry.example", "reg.test"),
    )
    .unwrap();
    let service = c.services.keys().next().unwrap().to_string();
    let f = FleetFile::from_yaml(
        "fleet: f\nhosts:\n  n1:\n    kind: node\n    gpus: []\n    bind: 127.0.0.1\n    ports: {from: 8300, to: 8300}\n    mount_roots: []\n",
    )
    .unwrap();
    let need = |recipe: &str, service: &str| RecipeReqs {
        recipe: recipe.into(),
        models: Default::default(),
        service_models: Default::default(),
        services: [(service.to_owned(), ServiceReq { concurrency: 1 })].into(),
    };
    let live = Live {
        host: HostName::try_new("n1").unwrap(),
        id: ContainerId("c".into()),
        deployment: DeploymentName::try_new("nowhere-0").unwrap(),
        name: "archaic-deploy-nowhere-0".into(),
        state: ContainerState::Running,
        spec_hash: Some("x".into()),
        fleet: Some("f".into()),
        image: "reg.test/x:1".into(),
        port: Some(8300),
    };
    let reqs = [need("lost", "nowhere"), need("r", &service)];
    let e = derive_placed_each(&reqs, &c, &f, std::slice::from_ref(&live)).unwrap_err();
    assert!(
        e.contains("no free port") && e.contains("recipe lost is refused"),
        "{e}"
    );
    let e = derive_placed_each(&reqs[1..], &c, &f, &[live]).unwrap_err();
    assert!(e.contains("no free port") && !e.contains("refused"), "{e}");
}
