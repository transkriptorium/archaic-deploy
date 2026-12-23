use std::collections::BTreeMap;

use archaic_deploy_core::{
    Described, LABEL_FLEET, LABEL_SERVICE, ServiceDescription, clean, describe_labels,
};
use serde_json::{Value, json};

fn whole() -> Value {
    json!({
        "schema": 1, "name": "lines", "version": "0.2.0",
        "title": {"en": "Line reader", "es": "Lector de líneas"},
        "path": "/page", "inputs": {"image": "image"}, "outputs": {"page": "doc"},
        "health": "/health",
        "memory": {"cpu": {"ram_mib": 4000}, "gpu": {"ram_mib": 3000, "gpu_mib": 2500}},
        "model": {"required": true, "tasks": ["line-reading"], "formats": ["torch"],
                  "architectures": ["crnn"], "max_mib": 2000, "path": "/models/current",
                  "args": ["--model", "{path}"], "env": {"LINES_MODEL": "{path}"}},
        "settings": [{"name": "LINES_BATCH", "type": "int", "default": "16",
                      "doc": {"en": "Lines read at once."}}],
    })
}

fn read(v: &Value) -> Result<ServiceDescription, String> {
    ServiceDescription::from_label(&v.to_string()).map_err(|e| e.to_string())
}

#[test]
fn a_whole_description_is_read() {
    let d = read(&whole()).unwrap();
    assert_eq!((d.name.as_ref(), d.version.as_str()), ("lines", "0.2.0"));
    assert_eq!(d.title["es"], "Lector de líneas");
    assert_eq!(d.outputs["page"], "doc");
    assert_eq!(d.memory.gpu.as_ref().unwrap().gpu_mib, 2500);
    let m = d.model.as_ref().unwrap();
    assert!(m.required);
    assert_eq!(m.args, ["--model", "{path}"]);
    assert_eq!(d.settings[0].default.as_deref(), Some("16"));
    // what the gateway keeps and gives on is the same thing
    let again = serde_json::to_string(&d).unwrap();
    assert_eq!(ServiceDescription::from_label(&again).unwrap(), d);
}

#[test]
fn the_least_a_service_must_say() {
    let d = read(&json!({"schema": 1, "name": "cut", "version": "1",
        "memory": {"cpu": {"ram_mib": 100}}}))
    .unwrap();
    assert_eq!(d.health, "/health");
    assert!(d.model.is_none() && d.memory.gpu.is_none() && d.inputs.is_empty());
}

#[test]
fn what_is_wrong_is_named_by_field() {
    let cases: [(&str, Value, &str); 15] = [
        ("/name", json!("Bad Name"), "name"),
        ("/version", json!(""), "version"),
        ("/memory", json!({}), "memory"),
        ("/memory/gpu/gpu_mib", json!("lots"), "memory.gpu.gpu_mib"),
        ("/memory/gpu/gpu_mib", json!(0), "memory.gpu.gpu_mib"),
        ("/health", json!("http://elsewhere.test/"), "health"),
        ("/health", json!("//elsewhere.test/"), "health"),
        ("/path", json!("page"), "path"),
        ("/inputs", json!({"a b": "image"}), "inputs"),
        ("/model/tasks", json!([]), "model.tasks"),
        ("/model/path", json!("/models/../etc"), "model.path"),
        ("/model/args", json!(["{home}"]), "model.args"),
        ("/model/env", json!({"a-b": "x"}), "model.env"),
        ("/settings/0/name", json!("no good"), "settings[0].name"),
        ("/title", json!({"english": "x"}), "title"),
    ];
    for (at, v, field) in cases {
        let mut d = whole();
        *d.pointer_mut(at).unwrap() = v.clone();
        let e = read(&d).expect_err(at);
        assert!(e.starts_with(&format!("{field}: ")), "{at} = {v}: {e}");
    }
    assert!(ServiceDescription::from_label("{").is_err());
}

#[test]
fn a_model_that_is_told_nowhere_is_refused() {
    let mut d = whole();
    d["model"]["args"] = json!([]);
    d["model"]["env"] = json!({});
    // the mount alone is enough: the service looks at a fixed place
    assert!(read(&d).is_ok());
    d["model"].as_object_mut().unwrap().remove("path");
    assert!(read(&d).unwrap_err().starts_with("model"));
}

#[test]
fn a_newer_schema_is_refused_in_words() {
    let mut d = whole();
    d["schema"] = json!(2);
    // also when the rest is not what this version knows
    d["memory"] = json!("whatever");
    let e = read(&d).unwrap_err();
    assert_eq!(e, "schema: 2 is newer than this program reads (1)");
}

#[test]
fn a_field_of_tomorrow_is_ignored() {
    let mut d = whole();
    d["function"] = json!({"name": "vote"});
    assert!(read(&d).is_ok());
}

#[test]
fn what_follows_the_description_is_refused() {
    let l = whole().to_string();
    assert!(ServiceDescription::from_label(&format!("{l}\n")).is_ok());
    for more in ["x", "{}", "\u{0}"] {
        assert!(
            ServiceDescription::from_label(&format!("{l}{more}")).is_err(),
            "{more:?}"
        );
    }
}

#[test]
fn a_field_quoted_from_the_label_is_cleaned_too() {
    let mut d = whole();
    d["inputs"] = json!({"a\u{202e}b": 7});
    let e = read(&d).unwrap_err();
    assert!(!e.contains('\u{202e}'), "{e:?}");
}

#[test]
fn too_long_a_label_is_not_read() {
    let mut d = whole();
    d["more"] = json!("x".repeat(17 << 10));
    assert!(read(&d).unwrap_err().contains("16 KiB"));
}

#[test]
fn text_is_cut_and_stripped_of_control_and_direction_marks() {
    assert_eq!(clean("a\u{202e}b\u{0}c\nd\u{2066}\u{200f}", 500), "abc d");
    // what shows nothing can make two names look the same
    assert_eq!(
        clean("li\u{200b}n\u{200d}e\u{feff}s\u{2060}\u{ad}\u{e0041}", 500),
        "lines"
    );
    assert_eq!(clean("  Líneas ñ  ", 500), "Líneas ñ");
    assert_eq!(clean(&"é".repeat(600), 500).chars().count(), 500);
    let mut d = whole();
    d["title"]["en"] = json!("Line\u{202e} reader");
    d["settings"][0]["doc"]["en"] = json!("x".repeat(900));
    let d = read(&d).unwrap();
    assert_eq!(d.title["en"], "Line reader");
    assert_eq!(d.settings[0].doc["en"].len(), 500);
}

#[test]
fn an_image_is_described_not_or_badly() {
    let label = |k: &str, v: String| BTreeMap::from([(k.to_string(), v)]);
    assert_eq!(describe_labels(&BTreeMap::new()), Described::No);
    assert_eq!(
        describe_labels(&label("maintainer", "x".into())),
        Described::No
    );
    let mut l = label(LABEL_SERVICE, whole().to_string());
    assert!(matches!(describe_labels(&l), Described::Yes(_)));
    // a container takes over its image's labels: one that names a fleet or a deployment passes for someone's container
    l.insert(LABEL_FLEET.into(), "main".into());
    match describe_labels(&l) {
        Described::Bad(why) => assert!(why.contains(LABEL_FLEET), "{why}"),
        d => panic!("{d:?}"),
    }
}
