use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use archaic_deploy_cli::{fleet::derive_all, run_with};
use archaic_deploy_core::*;
use async_trait::async_trait;
use serde_json::json;

const ENGINE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/fake-recipes.sh");
const REG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/reg-test.yaml");
const HOSTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/fleet-hosts.yaml"
);

struct Fake(Result<Vec<ManagedContainer>, HostError>, Vec<GpuInfo>);

#[async_trait]
impl ContainerRuntime for Fake {
    async fn start(&self, _: &ContainerSpec) -> Result<ContainerId, HostError> {
        unimplemented!()
    }
    async fn stop(&self, _: &ContainerId) -> Result<(), HostError> {
        unimplemented!()
    }
    async fn state(&self, _: &ContainerId) -> Result<ContainerState, HostError> {
        unimplemented!()
    }
    async fn logs(&self, _: &ContainerId, _: usize) -> Result<Vec<String>, HostError> {
        unimplemented!()
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        self.0.clone()
    }
    async fn pull(&self, _: &str) -> Result<(), HostError> {
        Ok(())
    }
}

#[async_trait]
impl GpuSource for Fake {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        Ok(self.1.clone())
    }
}

type Hosts = BTreeMap<HostName, Arc<dyn Host>>;

fn hosts(f: Fake) -> Hosts {
    BTreeMap::from([(
        HostName::try_new("gpu1").unwrap(),
        Arc::new(f) as Arc<dyn Host>,
    )])
}

/// What the recipes derive, as the containers `apply` would have left running.
fn applied() -> Vec<ManagedContainer> {
    let d = derive_all(
        &["transcribe-pages".into()],
        HOSTS.as_ref(),
        &[REG.into()],
        ENGINE,
        &[],
    )
    .unwrap();
    d.placed
        .deployments
        .iter()
        .map(|dep| {
            let spec = container_spec(dep, Some("example")).unwrap();
            ManagedContainer {
                name: String::new(),
                id: ContainerId(format!("c-{}", dep.name)),
                deployment: dep.name.clone(),
                state: ContainerState::Running,
                labels: spec.labels,
                image: spec.image,
                port: Some(dep.placement.port.into_inner()),
                port_ip: None,
                address: None,
            }
        })
        .collect()
}

async fn plan(extra: &[&str], h: Option<Hosts>) -> (i32, String, String) {
    let mut args: Vec<String> = ["archaic-deploy"].map(String::from).into();
    args.extend(
        [
            "plan",
            "--engine",
            ENGINE,
            "--hosts",
            HOSTS,
            "--catalogue",
            REG,
            "--recipes",
            "transcribe-pages",
        ]
        .map(String::from),
    );
    args.extend(extra.iter().map(|s| s.to_string()));
    let (mut out, mut err) = (vec![], vec![]);
    let code = run_with(args, h, &mut out, &mut err).await;
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[tokio::test]
async fn plan_on_applied_state_prints_no_changes_exit_0() {
    let (code, out, err) = plan(&[], Some(hosts(Fake(Ok(applied()), vec![])))).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.contains("no changes"), "{out}");
}

#[tokio::test]
async fn plan_with_changes_exits_3_and_table_lists_actions() {
    let (code, out, _) = plan(&[], Some(hosts(Fake(Ok(vec![]), vec![])))).await;
    assert_eq!(code, 3);
    assert!(out.starts_with("ACTION"), "{out}");
    assert!(out.contains("create  pero-0"), "{out}");
    assert!(out.contains("gpu1 gpu0: 0 -> "), "{out}");
}

#[tokio::test]
async fn plan_json_is_valid_and_has_budgets() {
    let (code, out, _) = plan(&["--json"], Some(hosts(Fake(Ok(vec![]), vec![])))).await;
    assert_eq!(code, 3);
    let p: archaic_deploy_core::Plan = serde_json::from_str(&out).unwrap();
    assert!(!p.budgets.is_empty() && p.budgets[0].before_mib == 0 && p.budgets[0].after_mib > 0);
}

#[tokio::test]
async fn plan_out_writes_the_json() {
    let f = std::env::temp_dir().join(format!("adeploy-plan-{}.json", std::process::id()));
    let mut args: Vec<String> = [
        "archaic-deploy",
        "plan",
        "--engine",
        ENGINE,
        "--hosts",
        HOSTS,
    ]
    .map(String::from)
    .into();
    args.extend(
        [
            "--out",
            f.to_str().unwrap(),
            "--catalogue",
            REG,
            "--recipes",
            "transcribe-pages",
        ]
        .map(String::from),
    );
    let (mut o, mut e) = (vec![], vec![]);
    let code = run_with(args, Some(hosts(Fake(Ok(vec![]), vec![]))), &mut o, &mut e).await;
    assert_eq!(code, 3);
    let p: archaic_deploy_core::Plan =
        serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
    std::fs::remove_file(&f).unwrap();
    assert_eq!(p.fleet, "example");
    assert!(p.has_changes());
}

#[tokio::test]
async fn unreachable_host_is_exit_1() {
    let h = hosts(Fake(Err(HostError::Unreachable("down".into())), vec![]));
    let (code, out, err) = plan(&[], Some(h)).await;
    assert_eq!(code, 1);
    assert!(err.contains("host gpu1"), "{err}");
    assert!(!out.contains("create"), "{out}");
}

#[tokio::test]
async fn usage_error_stays_2() {
    let (mut o, mut e) = (vec![], vec![]);
    let args = ["archaic-deploy", "plan", "--hosts", HOSTS]
        .map(String::from)
        .into();
    assert_eq!(run_with(args, None, &mut o, &mut e).await, 2);
}

#[tokio::test]
async fn server_leases_flow_into_the_warning() {
    let row = json!({"name": "pero-0", "service": "pero", "state": "ready", "url": null,
        "started_at": null, "last_failure": null, "gpu_memory_mib": null, "last_used": null,
        "restarts": 0, "host": "gpu1", "leases": 2});
    let app = axum::Router::new().route(
        "/v1/deployments",
        axum::routing::get(move || async move { axum::Json(vec![row]) }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let key = std::env::temp_dir().join(format!("adeploy-plan-key-{}", std::process::id()));
    std::fs::write(&key, "k\n").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (code, out, err) = plan(
        &["--server", &url, "--key-file", key.to_str().unwrap()],
        Some(hosts(Fake(Ok(applied()), vec![]))),
    )
    .await;
    std::fs::remove_file(&key).unwrap();
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.contains("pero-0 holds 2 active lease(s)"), "{out}");
}

fn busy_card() -> Vec<GpuInfo> {
    vec![GpuInfo {
        index: 0,
        total_mib: 49152,
        free_mib: 1000,
        holders: vec![GpuHolder {
            pid: Some(7),
            name: "other".into(),
            used_mib: 40000,
            container: None,
        }],
    }]
}

#[tokio::test]
async fn outside_use_warns_in_table_and_json() {
    let h = || hosts(Fake(Ok(vec![]), busy_card()));
    let (_, out, _) = plan(&[], Some(h())).await;
    assert!(out.contains("MiB used outside archaic-deploy"), "{out}");
    let (_, out, _) = plan(&["--json"], Some(h())).await;
    let p: archaic_deploy_core::Plan = serde_json::from_str(&out).unwrap();
    assert!(
        p.warnings
            .iter()
            .any(|w| w.contains("used outside archaic-deploy"))
    );
}

#[tokio::test]
async fn our_own_containers_are_not_outside_use() {
    let cards = vec![GpuInfo {
        index: 0,
        total_mib: 49152,
        free_mib: 0,
        holders: vec![],
    }];
    let (_, out, _) = plan(&[], Some(hosts(Fake(Ok(applied()), cards)))).await;
    assert!(!out.contains("outside"), "{out}");
}

#[tokio::test]
async fn foreign_container_is_listed() {
    let mut c = applied();
    c.push(ManagedContainer {
        name: String::new(),
        id: ContainerId("c-stray".into()),
        deployment: DeploymentName::try_new("stray").unwrap(),
        state: ContainerState::Running,
        labels: BTreeMap::from([("archaic-deploy.fleet".into(), "other".into())]),
        image: "x".into(),
        port: Some(9999),
        port_ip: None,
        address: None,
    });
    let (code, out, _) = plan(&[], Some(hosts(Fake(Ok(c), vec![])))).await;
    assert_eq!(code, 0);
    assert!(out.contains("foreign: stray on gpu1 (c-stray)"), "{out}");
}

#[tokio::test]
async fn json_and_out_together() {
    let f = std::env::temp_dir().join(format!("adeploy-plan-j-{}.json", std::process::id()));
    let (code, out, _) = plan(
        &["--json", "--out", f.to_str().unwrap()],
        Some(hosts(Fake(Ok(vec![]), vec![]))),
    )
    .await;
    let written = std::fs::read_to_string(&f).unwrap();
    std::fs::remove_file(&f).unwrap();
    assert_eq!(code, 3);
    assert_eq!(out.trim(), written.trim());
}

#[tokio::test]
async fn recipe_mode_keeps_a_running_deployment_on_its_card() {
    // Two equal cards: a fresh best fit puts everything on card 0, but qwen runs on card 1.
    let yaml = std::fs::read_to_string(HOSTS).unwrap().replace(
        "- {index: 0, total_mib: 49152}",
        "- {index: 0, total_mib: 49152}\n      - {index: 1, total_mib: 49152}",
    );
    let hf = std::env::temp_dir().join(format!("adeploy-plan-2gpu-{}.yaml", std::process::id()));
    std::fs::write(&hf, yaml).unwrap();
    let d = derive_all(
        &["transcribe-pages".into()],
        &hf,
        &[REG.into()],
        ENGINE,
        &[],
    )
    .unwrap();
    let live: Vec<ManagedContainer> = d
        .placed
        .deployments
        .iter()
        .map(|dep| {
            let mut dep = dep.clone();
            if dep.service == ServiceKind::Vllm {
                dep.placement.gpu = 1;
            }
            let spec = container_spec(&dep, Some("example")).unwrap();
            ManagedContainer {
                name: String::new(),
                id: ContainerId(format!("c-{}", dep.name)),
                deployment: dep.name.clone(),
                state: ContainerState::Running,
                labels: spec.labels,
                image: spec.image,
                port: Some(dep.placement.port.into_inner()),
                port_ip: None,
                address: None,
            }
        })
        .collect();
    let args: Vec<String> = [
        "archaic-deploy",
        "plan",
        "--engine",
        ENGINE,
        "--hosts",
        hf.to_str().unwrap(),
        "--catalogue",
        REG,
        "--recipes",
        "transcribe-pages",
    ]
    .map(String::from)
    .into();
    let (mut out, mut err) = (vec![], vec![]);
    let code = run_with(
        args,
        Some(hosts(Fake(Ok(live), vec![]))),
        &mut out,
        &mut err,
    )
    .await;
    let _ = std::fs::remove_file(&hf);
    let out = String::from_utf8(out).unwrap();
    assert_eq!(code, 0, "{out}{}", String::from_utf8_lossy(&err));
    assert!(out.contains("no changes"), "{out}");
}
