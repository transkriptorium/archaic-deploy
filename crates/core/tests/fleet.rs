use archaic_deploy_core::{FleetError, FleetFile};
use std::{fs, path::PathBuf};

fn example(name: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples")
        .join(name);
    fs::read_to_string(p).unwrap()
}

fn with(extra: &str) -> String {
    format!(
        "fleet: f\nhosts:\n  gpu1:\n    kind: agent\n    url: \"http://10.0.0.5:7070\"\n    key_env: ARCHAIC_DEPLOY_KEY_GPU1\n    gpus: [{{index: 0, total_mib: 49152}}]\n    bind: 10.0.0.5\n    ports: {{from: 8300, to: 8499}}\n{extra}"
    )
}

#[test]
fn example_fleet_files_parse() {
    let f = FleetFile::from_yaml(&example("fleet-hosts.yaml")).unwrap();
    assert_eq!(f.pins.len(), 1);
    assert_eq!(f.hosts_map().len(), 1);
}

#[test]
fn local_single_host_file_parses() {
    let f = FleetFile::from_yaml(&example("fleet-local.yaml")).unwrap();
    assert_eq!(f.hosts_map().len(), 1);
}

#[test]
fn pin_to_unknown_host_is_refused() {
    let e = FleetFile::from_yaml(&with("pins:\n  - {service: pero, host: nope}\n")).unwrap_err();
    assert!(matches!(e, FleetError::BadPin { .. }), "{e}");
}

#[test]
fn pin_port_outside_range_is_refused() {
    let e = FleetFile::from_yaml(&with(
        "pins:\n  - {service: pero, host: gpu1, port: 9000}\n",
    ))
    .unwrap_err();
    assert!(e.to_string().contains("outside"), "{e}");
}

#[test]
fn duplicate_gpu_index_is_refused() {
    let y = with("").replace(
        "gpus: [{index: 0, total_mib: 49152}]",
        "gpus: [{index: 0, total_mib: 1}, {index: 0, total_mib: 2}]",
    );
    assert!(matches!(
        FleetFile::from_yaml(&y).unwrap_err(),
        FleetError::BadHost { .. }
    ));
}

#[test]
fn agent_host_with_loopback_bind_is_refused() {
    let y = with("").replace("bind: 10.0.0.5", "bind: 127.0.0.1");
    let e = FleetFile::from_yaml(&y).unwrap_err();
    assert!(e.to_string().contains("loopback"), "{e}");
}

fn node(gpus: &str, extra: &str) -> String {
    format!(
        "fleet: f\nhosts:\n  cpu1:\n    kind: node\n    gpus: {gpus}\n    bind: 127.0.0.1\n    ports: {{from: 8300, to: 8399}}\n{extra}"
    )
}

#[test]
fn node_host_may_declare_no_gpus() {
    let f = FleetFile::from_yaml(&node("[]", "")).unwrap();
    assert!(!f.hosts.values().next().unwrap().draining);
}

#[test]
fn agent_host_still_needs_gpus() {
    let y = with("").replace("gpus: [{index: 0, total_mib: 49152}]", "gpus: []");
    let e = FleetFile::from_yaml(&y).unwrap_err();
    assert!(matches!(e, FleetError::BadHost { .. }), "{e}");
    assert!(e.to_string().contains("declares no gpus"), "{e}");
}

#[test]
fn validate_catches_a_duplicate_gpu_index_built_in_code() {
    let mut f = FleetFile::from_yaml(&with("")).unwrap();
    assert!(f.validate().is_ok());
    let h = f.hosts.values_mut().next().unwrap();
    h.gpus.push(h.gpus[0].clone());
    assert!(matches!(f.validate(), Err(FleetError::BadHost { .. })));
}
