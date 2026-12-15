use archaic_deploy_core::*;

const EXAMPLE: &str = include_str!("../../../examples/deployments.yaml");

fn dep(name: &str, host: &str, gpu: u32, port: u16, frac: f32, bind: &str) -> String {
    format!(
        "  - {{name: {name}, service: vllm, image: \"v/v:1\", settings: {{model: m/m, max_model_len: 1000, \
         gpu_memory_utilization: {frac}}}, placement: {{host: {host}, gpu: {gpu}, port: {port}, bind: {bind}}}, \
         policy: always_on}}\n"
    )
}

fn file(deps: &[String]) -> String {
    format!(
        "hosts:\n  gpu1: {{kind: agent, url: \"http://10.0.0.5:7070\", key_env: ARCHAIC_DEPLOY_KEY_GPU1}}\n  here: {{kind: local}}\ndeployments:\n{}",
        deps.concat()
    )
}

fn err(deps: &[String]) -> ConfigError {
    DeploymentsFile::from_yaml(&file(deps)).unwrap_err()
}

#[test]
fn parses_the_example_file() {
    let f = DeploymentsFile::from_yaml(EXAMPLE).unwrap();
    let d = &f.deployments[0];
    assert_eq!(d.name.as_ref() as &str, "qwen-vl");
    assert_eq!(d.placement.port.into_inner(), 8300);
    assert_eq!(d.policy.kind, PolicyKind::AlwaysOn);
    let gpu1: HostName = HostName::try_new("gpu1").unwrap();
    assert!(matches!(f.hosts[&gpu1], HostSpec::Agent { .. }));
    let Settings::Vllm(v) = &d.settings else {
        panic!("vllm settings")
    };
    assert_eq!(v.max_num_seqs, 256);
    // Round trip keeps the model.
    let again = DeploymentsFile::from_yaml(&serde_yaml::to_string(&f).unwrap()).unwrap();
    assert_eq!(again, f);
}

#[test]
fn parses_a_service_deployment_and_on_demand_policy() {
    let y = "hosts: {here: {kind: local}}\ndeployments:\n  - name: pero\n    service: pero\n    image: p:1\n    settings: {gpu_memory_mib: 2000}\n    placement: {host: here, gpu: 0, port: 8701, bind: 127.0.0.1}\n    policy: {kind: on_demand, idle_stop_minutes: 30}\n";
    let f = DeploymentsFile::from_yaml(y).unwrap();
    assert_eq!(f.deployments[0].policy.idle_stop_minutes.unwrap().get(), 30);
    assert!(matches!(f.deployments[0].settings, Settings::Service(_)));
    // vllm service with service settings is refused
    assert!(matches!(
        DeploymentsFile::from_yaml(&y.replace("service: pero", "service: vllm")),
        Err(ConfigError::SettingsMismatch { .. })
    ));
}

fn parse_err(y: &str) -> String {
    let e = DeploymentsFile::from_yaml(y).unwrap_err();
    assert!(matches!(e, ConfigError::Yaml(_)), "{e}");
    e.to_string()
}

#[test]
fn rejects_public_bind() {
    for bind in ["0.0.0.0", "8.8.8.8"] {
        let e = parse_err(&file(&[dep("a", "here", 0, 8300, 0.5, bind)]));
        assert!(e.contains("not loopback or private"), "{bind}: {e}");
    }
    assert!(BindAddr::new("fd00::1".parse().unwrap()).is_ok());
    assert!(matches!(
        BindAddr::new("2001:db8::1".parse().unwrap()),
        Err(ConfigError::BindNotPrivate(_))
    ));
}

#[test]
fn rejects_bad_fraction_port_and_empty_name() {
    parse_err(&file(&[dep("a", "here", 0, 8300, 1.5, "127.0.0.1")]));
    parse_err(&file(&[dep("a", "here", 0, 8300, 0.0, "127.0.0.1")]));
    parse_err(&file(&[dep("a", "here", 0, 8300, f32::NAN, "127.0.0.1")]));
    parse_err(&file(&[dep("a", "here", 0, 80, 0.5, "127.0.0.1")]));
    parse_err(&file(&[dep("a", "here", 0, 0, 0.5, "127.0.0.1")]));
    parse_err(&file(&[dep("\"\"", "here", 0, 8300, 0.5, "127.0.0.1")]));
}

#[test]
fn rejects_idle_stop_with_always_on() {
    let y = EXAMPLE.replace(
        "policy: always_on",
        "policy: {kind: always_on, idle_stop_minutes: 5}",
    );
    assert!(
        matches!(DeploymentsFile::from_yaml(&y), Err(ConfigError::Yaml(e)) if e.to_string().contains("idle_stop_minutes"))
    );
    // A misspelt key is not ignored.
    let y = EXAMPLE.replace(
        "policy: always_on",
        "policy: {kind: on_demand, idle_stop_minute: 30}",
    );
    parse_err(&y);
}

#[test]
fn rejects_duplicate_name() {
    let e = err(&[
        dep("a", "here", 0, 8300, 0.3, "127.0.0.1"),
        dep("a", "here", 1, 8301, 0.3, "127.0.0.1"),
    ]);
    assert!(matches!(e, ConfigError::DuplicateName { .. }), "{e}");
    assert!(e.to_string().contains("a and a"));
}

#[test]
fn rejects_same_host_and_port() {
    let e = err(&[
        dep("one", "here", 0, 8300, 0.3, "127.0.0.1"),
        dep("two", "here", 1, 8300, 0.3, "127.0.0.1"),
    ]);
    assert!(matches!(e, ConfigError::PortTaken { .. }), "{e}");
    let t = e.to_string();
    assert!(t.contains("one") && t.contains("two"), "{t}");
}

#[test]
fn rejects_unknown_host() {
    assert!(matches!(
        err(&[dep("a", "nowhere", 0, 8300, 0.5, "127.0.0.1")]),
        ConfigError::UnknownHost { .. }
    ));
}

#[test]
fn rejects_loopback_bind_on_agent_host() {
    assert!(matches!(
        err(&[dep("a", "gpu1", 0, 8300, 0.5, "127.0.0.1")]),
        ConfigError::LoopbackOnAgent { .. }
    ));
}

#[test]
fn gpu_fractions_sum_per_host_and_gpu() {
    let e = err(&[
        dep("one", "here", 0, 8300, 0.6, "127.0.0.1"),
        dep("two", "here", 0, 8301, 0.5, "127.0.0.1"),
    ]);
    assert!(matches!(e, ConfigError::GpuOversubscribed { .. }), "{e}");
    let t = e.to_string();
    assert!(t.contains("one") && t.contains("two"), "{t}");
    // Exactly 1.0, another gpu and another host are fine.
    let ok = file(&[
        dep("one", "here", 0, 8300, 0.55, "127.0.0.1"),
        dep("two", "here", 0, 8301, 0.45, "127.0.0.1"),
        dep("three", "here", 1, 8302, 0.9, "127.0.0.1"),
        dep("four", "gpu1", 0, 8300, 0.9, "10.0.0.5"),
    ]);
    DeploymentsFile::from_yaml(&ok).unwrap();
}

#[test]
fn check_collisions_guards_a_runtime_deploy() {
    let f = DeploymentsFile::from_yaml(EXAMPLE).unwrap();
    let mut d = f.deployments[0].clone();
    assert!(matches!(
        check_collisions(&f.deployments, &d),
        Err(ConfigError::DuplicateName { .. })
    ));
    d.name = DeploymentName::try_new("other").unwrap();
    assert!(matches!(
        check_collisions(&f.deployments, &d),
        Err(ConfigError::PortTaken { .. })
    ));
    d.placement.port = Port::try_new(8301).unwrap();
    // 0.55 + 0.55 on one gpu
    assert!(matches!(
        check_collisions(&f.deployments, &d),
        Err(ConfigError::GpuOversubscribed { .. })
    ));
    d.placement.gpu = 1;
    check_collisions(&f.deployments, &d).unwrap();
}

#[test]
fn rejects_bad_agent_host() {
    let bad_key = EXAMPLE.replace("ARCHAIC_DEPLOY_KEY_GPU1", "OTHER_KEY");
    assert!(matches!(
        DeploymentsFile::from_yaml(&bad_key),
        Err(ConfigError::BadHost { .. })
    ));
    let empty_key = EXAMPLE.replace("ARCHAIC_DEPLOY_KEY_GPU1", "\"\"");
    assert!(matches!(
        DeploymentsFile::from_yaml(&empty_key),
        Err(ConfigError::BadHost { .. })
    ));
    let ftp = EXAMPLE.replace("http://10.0.0.5:7070", "ftp://10.0.0.5:7070");
    assert!(matches!(
        DeploymentsFile::from_yaml(&ftp),
        Err(ConfigError::BadHost { .. })
    ));
}

#[test]
fn rejects_duplicate_keys() {
    let dup_host = EXAMPLE.replace("  here:\n    kind: local", "  gpu1:\n    kind: local");
    assert!(parse_err(&dup_host).contains("duplicate"));
    let dup_field = EXAMPLE.replace("service: vllm", "service: vllm\n    service: pero");
    assert!(parse_err(&dup_field).contains("duplicate"));
}

#[test]
fn validate_deployment_checks_host_and_bind_at_runtime() {
    let f = DeploymentsFile::from_yaml(EXAMPLE).unwrap();
    let mut d = f.deployments[0].clone();
    d.name = DeploymentName::try_new("other").unwrap();
    d.placement.gpu = 1;
    d.placement.port = Port::try_new(8301).unwrap();
    validate_deployment(&f.hosts, &f.deployments, &d).unwrap();
    d.placement.host = HostName::try_new("nowhere").unwrap();
    assert!(matches!(
        validate_deployment(&f.hosts, &f.deployments, &d),
        Err(ConfigError::UnknownHost { .. })
    ));
    d.placement.host = HostName::try_new("gpu1").unwrap();
    d.placement.bind = BindAddr::new("127.0.0.1".parse().unwrap()).unwrap();
    assert!(matches!(
        validate_deployment(&f.hosts, &f.deployments, &d),
        Err(ConfigError::LoopbackOnAgent { .. })
    ));
}

#[test]
fn old_deployments_files_without_fleet_still_load() {
    let f = DeploymentsFile::from_yaml(EXAMPLE).unwrap();
    assert_eq!(f.fleet, None);
    assert!(!serde_yaml::to_string(&f).unwrap().contains("fleet"));
    let y = format!("fleet: f1\n{EXAMPLE}");
    assert_eq!(
        DeploymentsFile::from_yaml(&y).unwrap().fleet.as_deref(),
        Some("f1")
    );
}
