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

fn err(deps: &[String]) -> String {
    DeploymentsFile::from_yaml(&file(deps))
        .unwrap_err()
        .to_string()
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
    assert!(DeploymentsFile::from_yaml(&y.replace("service: pero", "service: vllm")).is_err());
}

#[test]
fn rejects_public_bind() {
    for bind in ["0.0.0.0", "8.8.8.8"] {
        assert!(
            DeploymentsFile::from_yaml(&file(&[dep("a", "here", 0, 8300, 0.5, bind)])).is_err(),
            "{bind}"
        );
    }
    assert!(BindAddr::new("fd00::1".parse().unwrap()).is_ok());
    assert!(BindAddr::new("2001:db8::1".parse().unwrap()).is_err());
}

#[test]
fn rejects_bad_fraction_and_port() {
    assert!(
        DeploymentsFile::from_yaml(&file(&[dep("a", "here", 0, 8300, 1.5, "127.0.0.1")])).is_err()
    );
    assert!(
        DeploymentsFile::from_yaml(&file(&[dep("a", "here", 0, 80, 0.5, "127.0.0.1")])).is_err()
    );
}

#[test]
fn rejects_idle_stop_with_always_on() {
    let y = EXAMPLE.replace(
        "policy: always_on",
        "policy: {kind: always_on, idle_stop_minutes: 5}",
    );
    assert!(DeploymentsFile::from_yaml(&y).is_err());
}

#[test]
fn rejects_duplicate_name() {
    let e = err(&[
        dep("a", "here", 0, 8300, 0.3, "127.0.0.1"),
        dep("a", "here", 1, 8301, 0.3, "127.0.0.1"),
    ]);
    assert!(e.contains("a and a"), "{e}");
}

#[test]
fn rejects_same_host_and_port() {
    let e = err(&[
        dep("one", "here", 0, 8300, 0.3, "127.0.0.1"),
        dep("two", "here", 1, 8300, 0.3, "127.0.0.1"),
    ]);
    assert!(e.contains("one") && e.contains("two"), "{e}");
}

#[test]
fn rejects_unknown_host() {
    assert!(err(&[dep("a", "nowhere", 0, 8300, 0.5, "127.0.0.1")]).contains("nowhere"));
}

#[test]
fn rejects_loopback_bind_on_agent_host() {
    assert!(err(&[dep("a", "gpu1", 0, 8300, 0.5, "127.0.0.1")]).contains("non-loopback"));
}

#[test]
fn gpu_fractions_sum_per_host_and_gpu() {
    let e = err(&[
        dep("one", "here", 0, 8300, 0.6, "127.0.0.1"),
        dep("two", "here", 0, 8301, 0.5, "127.0.0.1"),
    ]);
    assert!(
        e.contains("one") && e.contains("two") && e.contains("over 1.0"),
        "{e}"
    );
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
    assert!(check_collisions(&f.deployments, &d).is_err());
    d.name = DeploymentName::try_new("other").unwrap();
    assert!(
        check_collisions(&f.deployments, &d).is_err(),
        "same host+port"
    );
    d.placement.port = Port::try_new(8301).unwrap();
    assert!(
        check_collisions(&f.deployments, &d).is_err(),
        "0.55 + 0.55 on one gpu"
    );
    d.placement.gpu = 1;
    check_collisions(&f.deployments, &d).unwrap();
}
