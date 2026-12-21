use archaic_deploy_core::types::HostName;
use archaic_deploy_fleet::{Bundle, BundleError, Fingerprint, Identity, PAIRING_TTL_SECS, Secret};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

fn bundle() -> Bundle {
    Bundle {
        control: "control.example:7443".into(),
        control_fp: Identity::generate("archaic-control").fingerprint(),
        node: HostName::try_new("node1".to_string()).unwrap(),
        secret: Secret::generate(),
        expires_at: 1_000 + PAIRING_TTL_SECS,
    }
}

fn encode_json(v: &serde_json::Value) -> String {
    format!("archaic-pair-v1.{}", URL_SAFE_NO_PAD.encode(v.to_string()))
}

#[test]
fn bundle_round_trips_and_has_the_v1_prefix() {
    let b = bundle();
    let s = b.encode();
    assert!(s.starts_with("archaic-pair-v1."), "{s}");
    assert_eq!(Bundle::decode(&s, 1_000).unwrap(), b);
    assert_eq!(Bundle::decode(&s, b.expires_at).unwrap(), b);
}

#[test]
fn expired_bundle_is_refused() {
    let b = bundle();
    assert!(matches!(
        Bundle::decode(&b.encode(), b.expires_at + 1),
        Err(BundleError::Expired)
    ));
}

#[test]
fn bundle_with_bad_fingerprint_is_refused() {
    let mut v = serde_json::to_value(bundle()).unwrap();
    v["control_fp"] = "sha256:xyz".into();
    assert!(matches!(
        Bundle::decode(&encode_json(&v), 0),
        Err(BundleError::Invalid(_))
    ));
}

#[test]
fn malformed_bundles_are_refused() {
    let good = serde_json::to_value(bundle()).unwrap();
    let mut cases = vec![
        "archaic-pair-v2.e30".to_string(),
        "archaic-pair-v1.!!!".to_string(),
        encode_json(&serde_json::json!({})),
    ];
    for (field, bad) in [
        ("secret", serde_json::json!("short")),
        ("node", serde_json::json!("no such node!")),
        ("control", serde_json::json!("control.example")),
        ("control", serde_json::json!("control.example:notaport")),
        ("control", serde_json::json!("https://control.example:7443")),
        ("control", serde_json::json!("control example:7443")),
        ("control", serde_json::json!("control.example/x:7443")),
        ("control", serde_json::json!("admin@control.example:7443")),
        ("control", serde_json::json!("::1:7443")),
    ] {
        let mut v = good.clone();
        v[field] = bad;
        cases.push(encode_json(&v));
    }
    let mut extra = good.clone();
    extra["admin"] = true.into();
    cases.push(encode_json(&extra));
    for s in cases {
        assert!(
            matches!(Bundle::decode(&s, 0), Err(BundleError::Invalid(_))),
            "{s}"
        );
    }
}

#[test]
fn control_may_be_a_hostname_or_an_ip() {
    for control in ["control.example:7443", "10.0.0.1:7443", "[::1]:7443"] {
        let mut b = bundle();
        b.control = control.into();
        assert_eq!(Bundle::decode(&b.encode(), 0).unwrap(), b, "{control}");
    }
}

#[test]
fn secret_debug_is_redacted() {
    let b = bundle();
    let text = b.encode();
    let raw: serde_json::Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(text.trim_start_matches("archaic-pair-v1."))
            .unwrap(),
    )
    .unwrap();
    let secret = raw["secret"].as_str().unwrap();
    assert_eq!(secret.len(), 43);
    assert!(!format!("{:?}", b.secret).contains(secret));
    assert!(!format!("{b:?}").contains(secret));
}

#[test]
fn secret_is_random_and_checks_against_its_hash() {
    let a = Secret::generate();
    let b = Secret::generate();
    assert_ne!(a.hash(), b.hash());
    assert!(a.matches(&a.hash()));
    assert!(!a.matches(&b.hash()));
    let _: Fingerprint = bundle().control_fp;
}
