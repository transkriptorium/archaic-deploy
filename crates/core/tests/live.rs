mod support;

use archaic_deploy_core::*;

#[test]
fn from_managed_reads_hash_and_fleet_labels() {
    let m = ManagedContainer {
        name: String::new(),
        id: ContainerId("c1".into()),
        deployment: DeploymentName::try_new("pero-0").unwrap(),
        state: ContainerState::Running,
        labels: [
            (LABEL_SPEC_HASH.to_string(), "abc".to_string()),
            (LABEL_FLEET.to_string(), "f1".to_string()),
        ]
        .into(),
        image: "img@sha256:1".into(),
        port: Some(8300),
        port_ip: None,
        address: None,
    };
    let l = Live::from_managed(HostName::try_new("gpu1").unwrap(), &m);
    assert_eq!(l.spec_hash.as_deref(), Some("abc"));
    assert!(l.is_ours("f1") && !l.is_ours("f2"));
    assert_eq!(l.image, "img@sha256:1");
    let bare = ManagedContainer {
        name: String::new(),
        labels: Default::default(),
        ..m
    };
    let l = Live::from_managed(HostName::try_new("gpu1").unwrap(), &bare);
    assert!(l.spec_hash.is_none() && l.fleet.is_none() && !l.is_ours("f1"));
}
