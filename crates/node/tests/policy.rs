mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{
    ContainerId, ContainerRuntime, ContainerSpec, ContainerState, DeploymentName, DeploymentsFile,
    Host, HostName, HostSpec, LABEL_DEPLOYMENT, LABEL_FLEET, Manager, Mount, Observed, Probe,
    ServiceKind, Timing,
};
use archaic_deploy_fleet::wire::NodeApply;
use archaic_deploy_node::PolicyHost;
use async_trait::async_trait;
use support::{FakeHost, FixedClock};

const DIGEST: &str = "a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";

/// A mount root holding `m1`, and a symlink `link` inside it that leads to /etc.
fn root() -> PathBuf {
    let r = std::env::temp_dir().join(format!("node-policy-{}", std::process::id()));
    std::fs::create_dir_all(r.join("m1")).unwrap();
    let _ = std::os::unix::fs::symlink("/etc", r.join("link"));
    r
}

fn guarded() -> (PolicyHost<FakeHost>, FakeHost) {
    let fake = FakeHost::default();
    let policy = AgentPolicy::for_node("reg.test", vec![root()]).unwrap();
    (
        PolicyHost::new(fake.clone(), policy, "fleet-a".into()),
        fake,
    )
}

fn good() -> ContainerSpec {
    ContainerSpec {
        name: "archaic-deploy-qwen".into(),
        image: format!("reg.test/archaic/deploy-qwen@sha256:{DIGEST}"),
        args: vec![],
        env: BTreeMap::new(),
        labels: BTreeMap::from([
            (LABEL_DEPLOYMENT.to_string(), "qwen".to_string()),
            (LABEL_FLEET.to_string(), "fleet-a".to_string()),
        ]),
        publish: Some(("127.0.0.1".parse().unwrap(), 8300, 8000)),
        gpu: 0,
        cpu_only: false,
        mounts: vec![Mount {
            host_path: root().join("m1").to_string_lossy().into_owned(),
            container_path: "/models".into(),
            read_only: true,
        }],
    }
}

type Bend = Box<dyn Fn(&mut ContainerSpec)>;

fn mount(path: PathBuf) -> impl Fn(&mut ContainerSpec) {
    move |s| s.mounts[0].host_path = path.to_string_lossy().into_owned()
}

#[tokio::test]
async fn each_violation_is_refused_at_start() {
    let named = |n: &'static str| {
        move |s: &mut ContainerSpec| {
            s.name = format!("archaic-deploy-{n}");
            s.labels.insert(LABEL_DEPLOYMENT.into(), n.into());
        }
    };
    let cases: Vec<(&str, Bend)> = vec![
        (
            "wrong host",
            Box::new(|s| s.image = format!("reg.test.evil.example/archaic/x@sha256:{DIGEST}")),
        ),
        (
            "tag, not digest",
            Box::new(|s| s.image = "reg.test/archaic/deploy-qwen:1".into()),
        ),
        (
            "digest-prefix trick",
            Box::new(|s| s.image = format!("reg.test/archaic/deploy-qwen@sha256:{DIGEST}x")),
        ),
        (
            "private bind",
            Box::new(|s| s.publish = Some(("10.0.0.5".parse().unwrap(), 8300, 8000))),
        ),
        (
            "mount via ..",
            Box::new(mount(root().join("m1/../../../etc"))),
        ),
        ("mount via symlink", Box::new(mount(root().join("link")))),
        (
            "no fleet label",
            Box::new(|s| {
                s.labels.remove(LABEL_FLEET);
            }),
        ),
        (
            "another fleet",
            Box::new(|s| {
                s.labels.insert(LABEL_FLEET.into(), "fleet-b".into());
            }),
        ),
        (
            "replaces another fleet's container",
            Box::new(named("other")),
        ),
        ("replaces an agent's container", Box::new(named("agent"))),
    ];
    let (host, fake) = guarded();
    for (why, bend) in cases {
        let mut spec = good();
        bend(&mut spec);
        let e = host.start(&spec).await.unwrap_err();
        assert!(
            matches!(e, archaic_deploy_core::HostError::Refused(_)),
            "{why}: {e}"
        );
    }
    assert!(
        fake.calls.lock().unwrap().is_empty(),
        "nothing reached the runtime"
    );

    // Control: the good spec starts, and so does a restart of our own container.
    host.start(&good()).await.unwrap();
    let mut ours = good();
    named("mine")(&mut ours);
    host.start(&ours).await.unwrap();
    assert_eq!(
        *fake.calls.lock().unwrap(),
        ["start archaic-deploy-qwen", "start archaic-deploy-mine"]
    );
}

#[tokio::test]
async fn stop_of_a_container_without_this_fleets_label_is_refused() {
    let (host, fake) = guarded();
    let id = |s: &str| ContainerId(s.into());
    for foreign in ["other", "agent"] {
        assert!(host.stop(&id(foreign)).await.is_err(), "{foreign}");
        assert!(host.state(&id(foreign)).await.is_err(), "{foreign}");
        assert!(host.logs(&id(foreign), 10).await.is_err(), "{foreign}");
    }
    // An id the runtime does not list (an unlabelled container, say) never reaches it.
    host.stop(&id("gateway")).await.unwrap();
    assert_eq!(
        host.state(&id("gateway")).await.unwrap(),
        ContainerState::Missing
    );
    assert!(fake.stopped.lock().unwrap().is_empty());
    assert!(fake.calls.lock().unwrap().is_empty());

    host.stop(&id("mine")).await.unwrap();
    host.logs(&id("mine"), 10).await.unwrap();
    assert_eq!(*fake.stopped.lock().unwrap(), ["mine"]);
    assert_eq!(*fake.calls.lock().unwrap(), ["logs mine"]);
}

#[tokio::test]
async fn pull_takes_only_an_allowed_pinned_image() {
    let (host, fake) = guarded();
    assert!(host.pull("reg.test/archaic/x:1").await.is_err());
    assert!(
        host.pull(&format!("reg.test.evil.example/x@sha256:{DIGEST}"))
            .await
            .is_err()
    );
    let image = format!("reg.test/archaic/x@sha256:{DIGEST}");
    host.pull(&image).await.unwrap();
    assert_eq!(*fake.calls.lock().unwrap(), [format!("pull {image}")]);
}

struct NoProbe;

#[async_trait]
impl Probe for NoProbe {
    async fn probe(&self, _: &url::Url, _: ServiceKind) -> Observed {
        Observed::default()
    }
}

#[tokio::test]
async fn every_start_path_goes_through_the_policy() {
    let (host, fake) = guarded();
    let node1 = HostName::try_new("node1").unwrap();
    let mgr = Manager::new(
        BTreeMap::from([(node1.clone(), Arc::new(host) as Arc<dyn Host>)]),
        BTreeMap::from([(node1, HostSpec::Local)]),
        Arc::new(NoProbe),
        Arc::new(FixedClock(1000)),
        Timing::default(),
    );
    mgr.set_fleet(Some("fleet-a".into()));
    let dep = |name: &str, image: &str, policy: &str, port: u16| {
        format!(
            "{{name: {name}, service: vllm, image: \"{image}\", settings: {{model: Qwen/Qwen3-VL-8B-Instruct, \
             max_model_len: 49152, gpu_memory_utilization: 0.3}}, placement: {{host: node1, gpu: 0, port: {port}, \
             bind: 127.0.0.1}}, policy: {policy}}}"
        )
    };
    let pinned = format!("reg.test/archaic/deploy-vllm@sha256:{DIGEST}");
    let file = DeploymentsFile::from_yaml(&format!(
        "hosts:\n  node1: {{kind: local}}\ndeployments:\n  - {}\n  - {}\n  - {}\n",
        dep(
            "always",
            "reg.test/archaic/deploy-vllm:1",
            "always_on",
            8300
        ),
        dep(
            "ondemand",
            "reg.test/archaic/deploy-vllm:1",
            "on_demand",
            8301
        ),
        dep("fine", &pinned, "on_demand", 8302),
    ))
    .unwrap();
    let n = |s: &str| DeploymentName::try_new(s).unwrap();

    // The launch at apply, the restart in reconcile, and an on-demand start.
    let _ = mgr.apply(&file).await;
    mgr.reconcile().await;
    assert!(mgr.start(&n("ondemand")).await.is_err());
    for name in ["always", "ondemand"] {
        let why = mgr
            .status(&n(name))
            .unwrap()
            .last_failure
            .unwrap_or_default();
        assert!(why.contains("not allowed"), "{name}: {why}");
    }
    assert!(
        mgr.status(&n("always")).unwrap().restarts >= 1,
        "reconcile retried"
    );
    assert!(fake.calls.lock().unwrap().is_empty());

    // The same path with a pinned image does reach the runtime.
    mgr.start(&n("fine")).await.unwrap();
    assert_eq!(*fake.calls.lock().unwrap(), ["start archaic-deploy-fine"]);
}

#[test]
fn a_wire_body_naming_live_foreign_or_fleet_is_refused() {
    let base = serde_json::json!({
        "plan_id": "p", "plan_hash": "h", "actor": "admin", "phase": "start",
        "items": [], "deployments": [], "allow_moves": false, "force_leases": false
    });
    serde_json::from_value::<NodeApply>(base.clone()).unwrap();
    for key in ["live", "foreign", "fleet"] {
        let mut body = base.clone();
        body[key] = serde_json::json!(["mine"]);
        assert!(
            serde_json::from_value::<NodeApply>(body).is_err(),
            "{key} was accepted"
        );
    }
}
