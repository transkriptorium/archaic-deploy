mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_core::{
    Closed, ContainerId, ContainerRuntime, ContainerSpec, ContainerState, DeploymentName,
    DeploymentsFile, Host, HostError, HostName, HostSpec, LABEL_DEPLOYMENT, LABEL_FLEET, Manager,
    Mount, Observed, Probe, ServiceKind, Timing,
};
use archaic_deploy_fleet::wire::NodeApply;
use archaic_deploy_node::PolicyHost;
use async_trait::async_trait;
use support::{FakeHost, FixedClock};

const DIGEST: &str = "a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";

/// `<base>/ro`, a read-only root holding `m1`, a symlink `link` to /etc and a
/// symlink `alias` to `m1`;
/// `<base>/rw`, a writable root. Real paths, as the control must send them.
fn base() -> PathBuf {
    let r = std::env::temp_dir().join(format!("node-policy-{}", std::process::id()));
    std::fs::create_dir_all(r.join("ro/m1")).unwrap();
    std::fs::create_dir_all(r.join("rw")).unwrap();
    let _ = std::os::unix::fs::symlink("/etc", r.join("ro/link"));
    let _ = std::os::unix::fs::symlink(r.join("ro/m1"), r.join("ro/alias"));
    r.canonicalize().unwrap()
}

fn ro(p: &str) -> PathBuf {
    base().join("ro").join(p)
}

fn rw(p: &str) -> PathBuf {
    base().join("rw").join(p)
}

fn guarded() -> (PolicyHost<FakeHost>, FakeHost) {
    let fake = FakeHost::default();
    let policy = AgentPolicy::for_node("reg.test", vec![ro("")], vec![rw("")]).unwrap();
    (
        PolicyHost::new(fake.clone(), policy, "fleet-a".into()).unwrap(),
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
        mounts: vec![
            Mount {
                host_path: ro("m1").to_string_lossy().into_owned(),
                container_path: "/models".into(),
                read_only: true,
                scratch: false,
            },
            Mount {
                host_path: rw("qwen").to_string_lossy().into_owned(),
                container_path: "/work".into(),
                read_only: false,
                scratch: false,
            },
        ],
        closed: None,
    }
}

type Bend = Box<dyn Fn(&mut ContainerSpec)>;

fn mount(path: PathBuf) -> impl Fn(&mut ContainerSpec) {
    // The read-only mount.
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
        ("mount via ..", Box::new(mount(ro("m1/../../../../etc")))),
        ("mount via symlink", Box::new(mount(ro("link")))),
        (
            "mount via a symlink that stays inside the root",
            Box::new(mount(ro("alias"))),
        ),
        (
            "writable mount in a read-only root",
            Box::new(|s| s.mounts[1].host_path = ro("m1").to_string_lossy().into_owned()),
        ),
        (
            "writable mount of another deployment's directory",
            Box::new(|s| s.mounts[1].host_path = rw("other").to_string_lossy().into_owned()),
        ),
        (
            "writable mount of the writable root itself",
            Box::new(|s| s.mounts[1].host_path = rw("").to_string_lossy().into_owned()),
        ),
        (
            "another loopback address",
            Box::new(|s| s.publish = Some(("127.0.0.2".parse().unwrap(), 8300, 8000))),
        ),
        (
            "IPv6 loopback bind",
            Box::new(|s| s.publish = Some(("::1".parse().unwrap(), 8300, 8000))),
        ),
        (
            "IPv6 unspecified bind",
            Box::new(|s| s.publish = Some(("::".parse().unwrap(), 8300, 8000))),
        ),
        (
            "IPv4-mapped loopback bind",
            Box::new(|s| s.publish = Some(("::ffff:127.0.0.1".parse().unwrap(), 8300, 8000))),
        ),
        (
            "userinfo in the image",
            Box::new(|s| s.image = format!("user@reg.test/archaic/deploy-qwen@sha256:{DIGEST}")),
        ),
        (
            "a label outside archaic-deploy",
            Box::new(|s| {
                s.labels.insert("traefik.enable".into(), "true".into());
            }),
        ),
        (
            "a deployment label that is not the name",
            Box::new(|s| {
                s.labels.insert(LABEL_DEPLOYMENT.into(), "mine".into());
            }),
        ),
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

    // Control: the good spec starts (the node made its writable directory), and so
    // does a restart of our own container.
    host.start(&good()).await.unwrap();
    assert!(rw("qwen").is_dir());
    let mut ours = good();
    named("mine")(&mut ours);
    ours.mounts[1].host_path = rw("mine").to_string_lossy().into_owned();
    host.start(&ours).await.unwrap();
    assert_eq!(
        *fake.calls.lock().unwrap(),
        ["start archaic-deploy-qwen", "start archaic-deploy-mine"]
    );
}

/// The attack: a container with a writable mount plants a directory there and
/// swaps it for a symlink to `/` while a second start mounts a path through it.
#[tokio::test]
async fn a_symlink_swap_or_a_mount_under_a_writable_dir_is_refused() {
    let (host, fake) = guarded();
    let mut first = good();
    first.mounts.truncate(1);
    first.mounts.push(Mount {
        host_path: rw("qwen").to_string_lossy().into_owned(),
        container_path: "/work".into(),
        read_only: false,
        scratch: false,
    });
    host.start(&first).await.unwrap();
    fake.calls.lock().unwrap().clear();

    // What the container can do inside its writable directory.
    std::fs::create_dir_all(rw("qwen/d/etc")).unwrap();
    let mut second = good();
    second.name = "archaic-deploy-second".into();
    second
        .labels
        .insert(LABEL_DEPLOYMENT.into(), "second".into());
    second.mounts = vec![Mount {
        host_path: rw("qwen/d/etc").to_string_lossy().into_owned(),
        container_path: "/x".into(),
        read_only: true,
        scratch: false,
    }];
    assert!(
        host.start(&second).await.is_err(),
        "nested under a writable dir"
    );
    std::fs::remove_dir_all(rw("qwen/d")).unwrap();
    std::os::unix::fs::symlink("/", rw("qwen/d")).unwrap();
    assert!(
        host.start(&second).await.is_err(),
        "through the swapped symlink"
    );

    // A writable directory that is a symlink is never used.
    let _ = std::os::unix::fs::symlink("/", rw("second"));
    second.mounts[0] = Mount {
        host_path: rw("second").to_string_lossy().into_owned(),
        container_path: "/x".into(),
        read_only: false,
        scratch: false,
    };
    assert!(
        host.start(&second).await.is_err(),
        "writable dir is a symlink"
    );

    // A swap after the check and before the create is caught by the re-check.
    std::fs::create_dir_all(ro("swap")).unwrap();
    second.mounts[0] = Mount {
        host_path: ro("swap").to_string_lossy().into_owned(),
        container_path: "/x".into(),
        read_only: true,
        scratch: false,
    };
    let swap = ro("swap");
    *fake.on_list.lock().unwrap() = Some(Box::new(move || {
        let _ = std::fs::remove_dir(&swap);
        let _ = std::os::unix::fs::symlink("/etc", &swap);
    }));
    let e = host.start(&second).await.unwrap_err();
    assert!(e.to_string().contains("changed on disk"), "{e}");
    assert!(fake.calls.lock().unwrap().is_empty(), "nothing started");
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
    let host = Arc::new(host);
    let node1 = HostName::try_new("node1").unwrap();
    let mgr = Manager::new(
        BTreeMap::from([(node1.clone(), host as Arc<dyn Host>)]),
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
    let calls = fake.calls.lock().unwrap().clone();
    assert!(
        matches!(&calls[..], [c] if c.starts_with("start archaic-deploy-fine-")),
        "{calls:?}"
    );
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

#[test]
fn policy_host_takes_only_a_node_policy() {
    let agent = AgentPolicy::new(vec!["reg.test/archaic/".into()], vec![]).unwrap();
    assert!(PolicyHost::new(FakeHost::default(), agent, "fleet-a".into()).is_err());
}

#[tokio::test]
async fn a_refused_start_leaves_no_writable_dir_behind() {
    let (host, fake) = guarded();
    let rw_mount = |dep: &str| Mount {
        host_path: rw(dep).to_string_lossy().into_owned(),
        container_path: "/work".into(),
        read_only: false,
        scratch: false,
    };
    // Refused by a later mount, after the writable one was made.
    let mut s = good();
    s.name = "archaic-deploy-fresh".into();
    s.labels.insert(LABEL_DEPLOYMENT.into(), "fresh".into());
    s.mounts = vec![
        rw_mount("fresh"),
        Mount {
            host_path: ro("link").to_string_lossy().into_owned(),
            container_path: "/etc2".into(),
            read_only: true,
            scratch: false,
        },
    ];
    assert!(host.start(&s).await.is_err());
    assert!(!rw("fresh").exists());
    // Refused after the check: the name belongs to another fleet's container.
    let mut s = good();
    s.name = "archaic-deploy-other".into();
    s.labels.insert(LABEL_DEPLOYMENT.into(), "other".into());
    s.mounts = vec![rw_mount("other")];
    assert!(host.start(&s).await.is_err());
    assert!(!rw("other").exists());
    // A dir that was there before a refusal stays: a running container may mount it.
    std::fs::create_dir_all(rw("other")).unwrap();
    assert!(host.start(&s).await.is_err());
    assert!(rw("other").is_dir());
    assert!(fake.calls.lock().unwrap().is_empty());
}

/// `<rw root>/<deployment>/<digits>`: made for the container with these digits, and gone with it.
#[tokio::test]
async fn a_scratch_folder_is_made_for_one_container_and_goes_with_it() {
    // one that lists what it started
    let policy = AgentPolicy::for_node("reg.test", vec![ro("")], vec![rw("")]).unwrap();
    let fake = support::fake::FakeHost::default();
    let host = PolicyHost::new(fake, policy, "fleet-a".into()).unwrap();
    let with = |digits: &str, folder: &str| {
        let mut s = good();
        s.name = format!("archaic-deploy-scr-{digits}");
        s.labels.insert(LABEL_DEPLOYMENT.into(), "scr".into());
        s.mounts[1].host_path = rw(&format!("scr/{folder}")).to_string_lossy().into_owned();
        s
    };
    for (digits, folder) in [
        ("0123abcd", "0123abce"),
        ("0123abcd", "data"),
        ("0123abcd", "0123abcd/deeper"),
        ("0123abcd", "../qwen/0123abcd"),
    ] {
        let r = host.start(&with(digits, folder)).await;
        assert!(matches!(r, Err(HostError::Refused(_))), "{folder}: {r:?}");
    }
    let id = host.start(&with("0123abcd", "0123abcd")).await.unwrap();
    let (own, other) = (rw("scr/0123abcd"), rw("scr/kept"));
    assert!(own.is_dir());
    std::fs::write(own.join("x"), "1").unwrap();
    std::fs::create_dir_all(&other).unwrap();
    host.stop(&id).await.unwrap();
    assert!(!own.exists());
    // the deployment's own folder, and what else lies in it, is nobody's to remove
    assert!(other.is_dir());
    // one that died left its folder: when it is started again it begins with an empty one
    host.start(&with("0123abcd", "0123abcd")).await.unwrap();
    std::fs::write(own.join("half"), "1").unwrap();
    host.start(&with("0123abcd", "0123abcd")).await.unwrap();
    assert_eq!(std::fs::read_dir(&own).unwrap().count(), 0);
    assert!(other.is_dir());
}

/// The control sends the spec, and could be wrong or taken over: the walls are checked again where the container starts.
#[tokio::test]
async fn a_glue_image_starts_only_behind_its_walls() {
    let glue = || ContainerSpec {
        image: format!("reg.test/archaic/glue-reading-vote@sha256:{DIGEST}"),
        args: vec!["8000".into()],
        cpu_only: true,
        mounts: vec![],
        closed: Some(Closed::Function),
        ..good()
    };
    let (host, fake) = guarded();
    host.start(&glue()).await.unwrap();
    assert_eq!(fake.calls.lock().unwrap().len(), 1);

    let (host, fake) = guarded();
    let cases: Vec<(&str, Bend)> = vec![
        ("no walls", Box::new(|s| s.closed = None)),
        (
            "those of the builder",
            Box::new(|s| s.closed = Some(Closed::Builder)),
        ),
        (
            "a way out it needs not",
            Box::new(|s| s.closed = Some(Closed::Publisher)),
        ),
        ("a card", Box::new(|s| s.cpu_only = false)),
        ("no port, so no user", Box::new(|s| s.publish = None)),
        ("an argument", Box::new(|s| s.args.push("--x".into()))),
        (
            "another port inside",
            Box::new(|s| s.args = vec!["22".into()]),
        ),
        (
            "a variable",
            Box::new(|s| drop(s.env.insert("LD_PRELOAD".into(), "x".into()))),
        ),
        (
            "a mount",
            Box::new(|s| s.mounts = vec![good().mounts.remove(0)]),
        ),
        (
            "no walls, and an image that does not say what it is",
            Box::new(|s| {
                *s = good();
                s.labels
                    .insert(LABEL_DEPLOYMENT.into(), "glue-vote-0".into());
                s.name = "archaic-deploy-glue-vote-0".into();
                s.mounts.clear();
            }),
        ),
        (
            "walls for another image",
            Box::new(|s| s.image = good().image),
        ),
    ];
    for (what, bend) in cases {
        let mut s = glue();
        bend(&mut s);
        assert!(host.start(&s).await.is_err(), "{what}");
    }
    assert!(fake.calls.lock().unwrap().is_empty(), "nothing started");
}
