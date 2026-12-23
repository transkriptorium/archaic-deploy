//! Needs a Docker daemon and the `registry:2` and `busybox` images:
//! `cargo test -p archaic-deploy-node --test docker_real -- --ignored`.

mod support;

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{
    Action, CombinedHost, Deployment, DeploymentName, HostName, PlanItem, StepOutcome, Timing,
};
use archaic_deploy_docker::DockerRuntime;
use archaic_deploy_fleet::wire::{NodeApply, NodeEvent, Phase};
use archaic_deploy_node::{Node, OptionalGpus, PolicyHost};
use support::fake::SwitchProbe;
use support::{FixedClock, temp_dir};

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(out.status.success(), "docker {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2 and busybox"]
async fn images_really_are_pulled_by_digest() {
    // A local registry holding one image that this daemon does not have.
    let reg = docker(&["run", "-d", "--rm", "-p", "127.0.0.1::5000", "registry:2"]);
    let port = docker(&["port", &reg, "5000"]);
    let registry = port
        .rsplit_once(':')
        .map(|(_, p)| format!("127.0.0.1:{p}"))
        .unwrap();
    let tag = format!("{registry}/archaic/sleeper:t");
    let made = docker(&["create", "busybox"]);
    docker(&["commit", "--change", r#"ENTRYPOINT ["sleep"]"#, &made, &tag]);
    docker(&["rm", &made]);
    let mut pushed = String::new();
    for _ in 0..50 {
        let out = Command::new("docker")
            .args(["push", &tag])
            .output()
            .unwrap();
        if out.status.success() {
            pushed = String::from_utf8(out.stdout).unwrap();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let digest = pushed
        .split_whitespace()
        .find(|w| w.starts_with("sha256:"))
        .expect("push names the digest")
        .to_string();
    docker(&["rmi", &tag]);
    let image = format!("{registry}/archaic/sleeper@{digest}");
    let cached = Command::new("docker")
        .args(["image", "inspect", &image])
        .output()
        .unwrap();
    assert!(!cached.status.success(), "the image must not be cached");

    let network = format!("archaic-deploy-node-test-{}", std::process::id());
    let rt = DockerRuntime::connect_local()
        .unwrap()
        .with_network(network.clone());
    let policy = AgentPolicy::for_node(&registry, vec![], vec![]).unwrap();
    let host = Arc::new(
        PolicyHost::new(
            CombinedHost {
                runtime: rt,
                gpus: OptionalGpus::<
                    archaic_deploy_agent::nvml::NvmlGpus<archaic_deploy_agent::nvml::Nvml>,
                >(None),
            },
            policy,
            "fleet-test".into(),
        )
        .unwrap(),
    );
    let dir = temp_dir("docker-real");
    std::fs::create_dir_all(&dir).unwrap();
    let me = HostName::try_new("node1").unwrap();
    let node = Arc::new(
        Node::load(
            host,
            me.clone(),
            "fleet-test".into(),
            dir.clone(),
            Arc::new(SwitchProbe::up()),
            Arc::new(FixedClock(1)),
            Timing {
                start_timeout_secs: 30,
                ..Timing::default()
            },
            Duration::from_millis(100),
            Duration::from_secs(300),
        )
        .await,
    );
    let d: Deployment = serde_json::from_value(serde_json::json!({
        "name": "sleeper",
        "service": "kraken",
        "image": image,
        "settings": {"gpu_memory_mib": 0},
        "placement": {"host": "node1", "gpu": 0, "port": free_port(), "bind": "127.0.0.1", "cpu_only": true},
        "policy": "always_on",
    }))
    .unwrap();
    let mut evs = node.subscribe();
    let a = NodeApply {
        plan_id: "p1".into(),
        plan_hash: "h".into(),
        actor: "test".into(),
        phase: Phase::Start,
        items: vec![PlanItem {
            name: DeploymentName::try_new("sleeper").unwrap(),
            action: Action::Create,
            host: me,
            from: None,
            to: Some(d.placement.clone()),
            container: None,
            leases: None,
            reason: String::new(),
            interrupts: None,
        }],
        deployments: vec![d],
        allow_moves: false,
        force_leases: false,
        proceed_without: Default::default(),
    };
    node.desired(a).await.map_err(|e| format!("{e:?}")).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if let Ok(NodeEvent::Apply(e)) = evs.recv().await
                && !matches!(e.step.outcome, StepOutcome::Progress { .. })
            {
                return e.step.outcome;
            }
        }
    })
    .await
    .unwrap();
    let running = docker(&[
        "inspect",
        "-f",
        "{{.State.Running}}",
        "archaic-deploy-sleeper",
    ]);

    docker(&["stop", "archaic-deploy-sleeper"]);
    docker(&["rm", "archaic-deploy-sleeper"]);
    docker(&["rmi", &image]);
    docker(&["stop", &reg]);
    docker(&["network", "rm", &network]);
    let _ = std::fs::remove_dir_all(dir);
    assert_eq!(outcome, StepOutcome::Started);
    assert_eq!(running, "true");
}
