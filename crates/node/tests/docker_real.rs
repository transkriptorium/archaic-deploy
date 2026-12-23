//! Needs a Docker daemon and the `registry:2` and `busybox` images:
//! `cargo test -p archaic-deploy-node --test docker_real -- --ignored`.

mod support;

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{
    Action, CombinedHost, ContainerId, Deployment, DeploymentName, Fail, HostName, PlanItem, Port,
    Settings, StepOutcome, Timing, container_spec,
};
use archaic_deploy_docker::DockerRuntime;
use archaic_deploy_fleet::wire::{NodeApply, NodeEvent, Phase};
use archaic_deploy_node::{Node, OptionalGpus, PolicyHost, Refusal};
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
    let work = temp_dir("docker-real-work");
    std::fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let policy = AgentPolicy::for_node(&registry, vec![], vec![work.clone()]).unwrap();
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
        "settings": {"gpu_memory_mib": 0, "mounts": [{"host_path": work.join("sleeper"), "container_path": "/work", "read_only": false, "scratch": true}]},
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
        deployments: vec![d.clone()],
        allow_moves: false,
        force_leases: false,
        proceed_without: Default::default(),
    };
    let settled = async |a: NodeApply, evs: &mut tokio::sync::broadcast::Receiver<NodeEvent>| {
        let n = a.items.len();
        loop {
            match node.desired(a.clone()).await {
                Ok(()) => break,
                Err(Refusal::Busy) => tokio::time::sleep(Duration::from_millis(50)).await,
                // the end of the test clears up
                Err(e) => return vec![StepOutcome::Failed(Fail::NotStarted(format!("{e:?}")))],
            }
        }
        let mut all = Vec::new();
        while !all.contains(&StepOutcome::Ready) || all.len() < n {
            if let Ok(NodeEvent::Apply(e)) = evs.recv().await
                && !matches!(e.step.outcome, StepOutcome::Progress { .. })
            {
                all.push(e.step.outcome);
            }
        }
        all
    };
    let named = |d: &Deployment| container_spec(d, None).unwrap().name;
    let outcome = tokio::time::timeout(Duration::from_secs(120), settled(a.clone(), &mut evs));
    let outcome = outcome.await.unwrap();
    let old = named(&d);
    let running = docker(&["inspect", "-f", "{{.State.Running}}", &old]);
    let digits = old.rsplit('-').next().unwrap().to_owned();
    let made = work.join("sleeper").join(&digits).is_dir();

    // another content: it starts beside the old one, which goes with its scratch folder when the new one is ready
    let mut new = d.clone();
    let Settings::Service(s) = &mut new.settings else {
        panic!()
    };
    s.env.insert("CHANGED".into(), "1".into());
    new.placement.port = Port::try_new(free_port()).unwrap();
    let mut b = a;
    b.items[0].action = Action::Update;
    b.items[0].leases = Some(0);
    b.items[0].from = Some(d.placement.clone());
    b.items[0].to = Some(new.placement.clone());
    let id = docker(&["inspect", "-f", "{{.Id}}", &old]);
    b.items[0].container = Some(ContainerId(id));
    b.deployments = vec![new.clone()];
    let change = tokio::time::timeout(Duration::from_secs(120), settled(b, &mut evs));
    let change = change.await;
    let mut left = String::new();
    for _ in 0..100 {
        left = docker(&[
            "ps",
            "-a",
            "--filter",
            "name=archaic-deploy-sleeper",
            "--format",
            "{{.Names}}",
        ]);
        if left == named(&new) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    let cleared = !work.join("sleeper").join(&digits).exists();

    for c in [&old, &named(&new)] {
        let _ = Command::new("docker").args(["rm", "-f", c]).output();
    }
    docker(&["rmi", &image]);
    docker(&["stop", &reg]);
    docker(&["network", "rm", &network]);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(work);
    assert_eq!(outcome[0], StepOutcome::Started);
    assert!(made && cleared, "{made} {cleared}");
    let change = change.unwrap();
    assert_eq!(change[0], StepOutcome::Started, "{change:?}");
    assert_eq!(
        left,
        named(&new),
        "the old one is gone and the new one runs"
    );
    assert_eq!(running, "true");
}
