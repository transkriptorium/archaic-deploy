//! Needs a Docker daemon and the `registry:2` and `busybox` images:
//! `cargo test -p archaic-deploy-node --test docker_real -- --ignored`.

mod support;

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_agent::{AgentPolicy, HttpProbe};
use archaic_deploy_core::{
    Action, Closed, CombinedHost, ContainerId, ContainerRuntime, ContainerSpec, Deployment,
    DeploymentName, Fail, HostName, LABEL_DEPLOYMENT, LABEL_FLEET, PlanItem, Port, Probe,
    ServiceKind, Settings, StepOutcome, Timing, container_spec,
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

/// A local registry with one image, and that image by its digest: `(registry's container, registry, image)`.
async fn pushed(name: &str, changes: &[&str], prepare: &[&str]) -> (String, String, String) {
    let reg = docker(&["run", "-d", "--rm", "-p", "127.0.0.1::5000", "registry:2"]);
    let port = docker(&["port", &reg, "5000"]);
    let registry = port
        .rsplit_once(':')
        .map(|(_, p)| format!("127.0.0.1:{p}"))
        .unwrap();
    let tag = format!("{registry}/archaic/{name}:t");
    let made = docker(&[&["create", "busybox"], prepare].concat());
    docker(&["start", "-a", &made]);
    let mut commit = vec!["commit"];
    for c in changes {
        commit.extend(["--change", c]);
    }
    commit.extend([made.as_str(), tag.as_str()]);
    docker(&commit);
    docker(&["rm", &made]);
    let mut out = String::new();
    for _ in 0..50 {
        let o = Command::new("docker")
            .args(["push", &tag])
            .output()
            .unwrap();
        if o.status.success() {
            out = String::from_utf8(o.stdout).unwrap();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let digest = out
        .split_whitespace()
        .find(|w| w.starts_with("sha256:"))
        .expect("push names the digest");
    let image = format!("{registry}/archaic/{name}@{digest}");
    docker(&["rmi", &tag]);
    (reg, registry, image)
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2 and busybox"]
async fn images_really_are_pulled_by_digest() {
    // A local registry holding one image that this daemon does not have.
    let (reg, registry, image) = pushed("sleeper", &[r#"ENTRYPOINT ["sleep"]"#], &["true"]).await;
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
            Duration::from_secs(600),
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

/// What the kernel and Docker make of the walls, seen from inside.
#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2 and busybox"]
async fn a_closed_container_is_closed() {
    let serve = r#"ENTRYPOINT ["sh", "-c", "exec httpd -f -p $0 -h /www"]"#;
    let page = ["sh", "-c", r#"mkdir /www; echo '{"ok":true}' >/www/health"#];
    let (reg, registry, image) = pushed("glue-probe-fn", &[serve], &page).await;
    let network = format!("archaic-deploy-node-test-closed-{}", std::process::id());
    let inside = format!("{network}-closed");
    let rt = DockerRuntime::connect_local()
        .unwrap()
        .with_network(network);
    let policy = AgentPolicy::for_node(&registry, vec![], vec![]).unwrap();
    let host = PolicyHost::new(rt, policy, "fleet-test".into()).unwrap();
    host.pull(&image).await.unwrap();
    let spec = |n: &str| ContainerSpec {
        name: format!("archaic-deploy-{n}"),
        image: image.clone(),
        args: vec!["8000".into()],
        env: Default::default(),
        labels: [(LABEL_DEPLOYMENT, n), (LABEL_FLEET, "fleet-test")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into(),
        publish: Some(([127, 0, 0, 1].into(), free_port(), 8000)),
        gpu: 0,
        cpu_only: true,
        mounts: vec![],
        closed: Some(Closed::Function),
    };
    let (one, two) = (spec("closed-test-1"), spec("closed-test-2"));
    let mut ids = vec![];
    for s in [&one, &two] {
        ids.push(host.start(s).await.unwrap());
    }
    let all = host.list_managed().await.unwrap();
    let at = |id| all.iter().find(|c| c.id == id).unwrap().clone();
    let (a, b) = (at(ids[0].clone()), at(ids[1].clone()));
    let mut answers = false;
    for _ in 0..50 {
        let url = format!("http://{}", a.address.unwrap()).parse().unwrap();
        let seen = HttpProbe::new().probe(&url, ServiceKind::Kraken).await;
        answers = seen.health.is_some_and(|h| h.ok);
        if answers {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // a shell in the first one, as its user; true when the command says 0
    let sh = |cmd: &str| {
        let out = Command::new("docker")
            .args(["exec", &one.name, "sh", "-c", cmd])
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )
    };
    let users: Vec<_> = [&one, &two]
        .map(|s| docker(&["exec", &s.name, "id", "-u"]))
        .into();
    let caps = sh("grep CapEff /proc/self/status").1;
    let privileges = sh("grep NoNewPrivs /proc/self/status").1;
    let writes = ["/x", "/www/x", "/tmp/x"].map(|p| sh(&format!("touch {p}")).0);
    let other = b.address.unwrap();
    let ways = [
        format!("nc -w 2 {} {} </dev/null", other.ip(), other.port()),
        "nc -w 2 1.1.1.1 443 </dev/null".into(),
        "nslookup example.com".into(),
    ]
    .map(|c| sh(&c).0);
    let limits = sh("cd /sys/fs/cgroup; cat pids.max memory.max memory.swap.max cpu.max").1;
    // the 256 are for the whole container, its server among them: this shell ends when it can start no more
    let crowd = sh("i=0; while [ $i -lt 300 ]; do sleep 5 & i=$((i+1)); done").0;
    let up = host.state(&ids[1]).await.unwrap();

    for id in &ids {
        host.stop(id).await.unwrap();
    }
    docker(&["rmi", &image]);
    docker(&["stop", &reg]);
    docker(&["network", "rm", &inside]);

    assert!(answers, "the machine does not reach it at {:?}", a.address);
    assert_eq!(a.port, one.publish.map(|p| p.1));
    assert_eq!(users, [&one, &two].map(|s| s.user().unwrap().to_string()));
    assert_ne!(users[0], users[1]);
    assert!(caps.ends_with("0000000000000000"), "{caps}");
    assert!(privileges.ends_with('1'), "{privileges}");
    assert_eq!(writes, [false; 3], "it can write");
    assert_eq!(
        ways, [false; 3],
        "the other container, an address outside, a name"
    );
    let memory = (2304_u64 << 20).to_string();
    assert_eq!(
        limits.lines().collect::<Vec<_>>(),
        ["256", &memory, "0", "100000 100000"]
    );
    assert!(!crowd, "300 processes at once");
    assert_eq!(up, archaic_deploy_core::ContainerState::Running);
}

/// The program itself, over the tunnel, with a service that answers. `ARCHAIC_NODE_BINARY` names another one to try, as the
/// node of an earlier version beside a control of this one: such a node stops the old container first, and the plan says so.
#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2 and busybox"]
async fn a_change_on_a_real_node_is_what_the_plan_says() {
    use archaic_deploy_core::{
        Interrupts, Live, ManagedContainer, Placed, VERSION_HEADER, make_plan,
    };
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use futures_util::StreamExt;

    let binary = std::env::var("ARCHAIC_NODE_BINARY")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_archaic-deploy-node").to_owned());
    let serve = r#"ENTRYPOINT ["sh", "-c", "exec httpd -f -p $0 -h /www"]"#;
    let page = ["sh", "-c", r#"mkdir /www; echo '{"ok":true}' >/www/health"#];
    let (reg, registry, image) = pushed("answers", &[serve], &page).await;
    let had_network = Command::new("docker")
        .args(["network", "inspect", archaic_deploy_node::NETWORK])
        .output()
        .unwrap()
        .status
        .success();
    let control = support::control().await;
    let dir = temp_dir("docker-real-node");
    let me = support::paired_state(&dir, &control);
    // a fleet of its own, so that nothing else on this machine is touched
    let fleet = format!("fleet-test-{}", std::process::id());
    let state = dir.join("control.json");
    let text = std::fs::read_to_string(&state).unwrap();
    std::fs::write(&state, text.replace("fleet-a", &fleet)).unwrap();
    let mut node = Command::new(&binary)
        .args([
            "run",
            "--allow-registry",
            &registry,
            "--heartbeat-secs",
            "1",
        ])
        .arg("--state-dir")
        .arg(&dir)
        .spawn()
        .unwrap();
    let name = format!("answers-{}", std::process::id());
    let dep = |port: u16, v: &str| -> Deployment {
        serde_json::from_value(serde_json::json!({
            "name": name, "service": "kraken", "image": image,
            "settings": {"gpu_memory_mib": 0, "args": [], "env": {"V": v}},
            "placement": {"host": "node1", "gpu": 0, "port": port, "bind": "127.0.0.1", "cpu_only": true},
            "policy": "always_on",
        }))
        .unwrap()
    };
    let (old, new) = (dep(free_port(), "1"), dep(free_port(), "2"));
    let last = dep(free_port(), "3");
    let run = async {
        let conn = control.node_conn(&me, &Default::default()).await;
        let q = Request::get("/node/v1/events").body(Body::empty()).unwrap();
        let res = conn.send(q).await.unwrap();
        let is_old = !res.headers().contains_key(VERSION_HEADER);
        let mut evs = Box::pin(archaic_deploy_fleet::sse_events(res.into_body(), 1 << 20));
        let mut seen: Vec<ManagedContainer> = vec![];
        let mut orders = vec![];
        for (id, d) in [("p1", &old), ("p2", &new), ("p3", &last)] {
            // as a control does it: from the last heartbeat to a plan, and the plan to the node
            let placed = Placed {
                deployments: vec![d.clone()],
                budgets: vec![],
            };
            let me = HostName::try_new("node1").unwrap();
            let live: Vec<_> = seen
                .iter()
                .map(|c| Live::from_managed(me.clone(), c))
                .collect();
            let mut plan = make_plan(
                &fleet,
                &placed,
                &live,
                Some(&Default::default()),
                &Default::default(),
            )
            .unwrap();
            if is_old {
                plan.on_old_nodes(&[me].into());
            }
            if id == "p3" {
                assert!(plan.stop_first(&d.name));
            }
            let why = plan.items[0].interrupts;
            let a = NodeApply {
                plan_id: id.into(),
                plan_hash: "h".into(),
                actor: "test".into(),
                phase: Phase::Start,
                items: plan.items,
                deployments: vec![d.clone()],
                allow_moves: false,
                force_leases: false,
                proceed_without: Default::default(),
            };
            let q = Request::put("/node/v1/desired")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&a).unwrap()))
                .unwrap();
            assert_eq!(conn.send(q).await.unwrap().status(), StatusCode::ACCEPTED);
            let mut steps = vec![];
            while let Some(ev) = evs.next().await {
                match ev.unwrap() {
                    NodeEvent::Apply(e) if e.plan_id == id => match e.step.outcome {
                        StepOutcome::Progress { .. } => {}
                        o => steps.push(o),
                    },
                    NodeEvent::Heartbeat(h) if h.desired_plan.as_deref() == Some(id) => {
                        seen = h.containers;
                        break;
                    }
                    _ => {}
                }
            }
            orders.push((why, steps));
        }
        (is_old, orders, seen)
    };
    let r = tokio::time::timeout(Duration::from_secs(180), run).await;
    let _ = node.kill();
    let _ = node.wait();
    let label = format!("label={LABEL_FLEET}={fleet}");
    for c in docker(&["ps", "-aq", "--filter", &label]).lines() {
        docker(&["rm", "-f", c]);
    }
    let _ = Command::new("docker").args(["rmi", &image]).output();
    docker(&["stop", &reg]);
    if !had_network {
        let _ = Command::new("docker")
            .args(["network", "rm", archaic_deploy_node::NETWORK])
            .output();
    }
    let _ = std::fs::remove_dir_all(dir);
    let (is_old, orders, seen) = r.expect("the node did what it was told in time");
    println!("{binary}: old {is_old}, {orders:?}");
    let (started, ready, stopped) = (
        StepOutcome::Started,
        StepOutcome::Ready,
        StepOutcome::Stopped,
    );
    assert_eq!(orders[0], (None, vec![started.clone(), ready.clone()]));
    let first = vec![stopped.clone(), started.clone(), ready.clone()];
    let want = match is_old {
        true => (Some(Interrupts::OldNode), first.clone()),
        false => (None, vec![started, ready, stopped]),
    };
    assert_eq!(orders[1], want);
    // confirmed by name, and the real Docker says beforehand that it has the image
    let want = if is_old {
        Interrupts::OldNode
    } else {
        Interrupts::Asked
    };
    assert_eq!(orders[2], (Some(want), first));
    let ports: Vec<_> = seen.iter().map(|c| c.port).collect();
    assert_eq!(ports, [Some(last.placement.port.into_inner())]);
}

/// The way back and forth: this node, then the one that `ARCHAIC_NODE_BINARY` names (0.5.0), a crash there, and this one again. The
/// crash leaves a dead container beside the one that runs; the next plan deletes it, and nobody has to do it by hand.
/// `ARCHAIC_NODE_THIS` names another program than the one of this repository, to see what it does.
#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2 and busybox, and ARCHAIC_NODE_BINARY of 0.5.0"]
async fn a_crash_on_the_way_back_is_cleared_by_the_next_plan() {
    use archaic_deploy_core::{Live, Placed, make_plan};
    use axum::body::Body;
    use axum::http::Request;
    use futures_util::StreamExt;
    let old = std::env::var("ARCHAIC_NODE_BINARY").expect("ARCHAIC_NODE_BINARY of 0.5.0");
    let this = std::env::var("ARCHAIC_NODE_THIS")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_archaic-deploy-node").to_owned());
    let serve = r#"ENTRYPOINT ["sh", "-c", "exec httpd -f -p $0 -h /www"]"#;
    let page = ["sh", "-c", r#"mkdir /www; echo '{"ok":true}' >/www/health"#];
    let (reg, registry, image) = pushed("crashes", &[serve], &page).await;
    let had_network = Command::new("docker")
        .args(["network", "inspect", archaic_deploy_node::NETWORK])
        .output()
        .unwrap()
        .status
        .success();
    let control = support::control().await;
    let dir = temp_dir("docker-real-crash");
    let me = support::paired_state(&dir, &control);
    let fleet = format!("fleet-test-{}", std::process::id());
    let state = dir.join("control.json");
    let text = std::fs::read_to_string(&state).unwrap();
    std::fs::write(&state, text.replace("fleet-a", &fleet)).unwrap();
    let label = format!("label={LABEL_FLEET}={fleet}");
    let there = || {
        let f = "{{.Names}} {{.State}}";
        let all = docker(&["ps", "-a", "--filter", &label, "--format", f]);
        let mut all: Vec<String> = all.lines().map(str::to_owned).collect();
        all.sort();
        all
    };
    struct Running(std::process::Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let node = |b: &str| {
        let mut c = Command::new(b);
        c.args(["run", "--allow-registry", &registry]);
        c.args(["--heartbeat-secs", "1", "--state-dir"]).arg(&dir);
        Running(c.spawn().unwrap())
    };
    let name = format!("crashes-{}", std::process::id());
    let d: Deployment = serde_json::from_value(serde_json::json!({
        "name": name, "service": "kraken", "image": image,
        "settings": {"gpu_memory_mib": 0},
        "placement": {"host": "node1", "gpu": 0, "port": free_port(), "bind": "127.0.0.1", "cpu_only": true},
        "policy": "always_on",
    }))
    .unwrap();
    let host = HostName::try_new("node1").unwrap();
    // connects, takes a heartbeat that `ok` likes, plans from it, sends the plan's part for `phase`, and waits until it is done
    let plan = async |id: &str, phase: Phase, ok: &dyn Fn(usize) -> bool| {
        let conn = control.node_conn(&me, &Default::default()).await;
        let q = Request::get("/node/v1/events").body(Body::empty()).unwrap();
        let res = conn.send(q).await.unwrap();
        let mut evs = Box::pin(archaic_deploy_fleet::sse_events(res.into_body(), 1 << 20));
        let live: Vec<_> = loop {
            if let Some(Ok(NodeEvent::Heartbeat(h))) = evs.next().await
                && ok(h.containers.len())
            {
                let of = |c| Live::from_managed(host.clone(), c);
                break h.containers.iter().map(of).collect();
            }
        };
        let placed = Placed {
            deployments: vec![d.clone()],
            budgets: vec![],
        };
        let none = Default::default();
        let p = make_plan(&fleet, &placed, &live, Some(&none), &Default::default()).unwrap();
        let a = NodeApply {
            plan_id: id.into(),
            plan_hash: "h".into(),
            actor: "test".into(),
            phase,
            items: p.items,
            deployments: vec![d.clone()],
            allow_moves: false,
            force_leases: false,
            proceed_without: Default::default(),
        };
        let q = Request::put("/node/v1/desired")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&a).unwrap()))
            .unwrap();
        let st = conn.send(q).await.unwrap().status();
        while st.is_success() {
            if let Some(Ok(NodeEvent::Heartbeat(h))) = evs.next().await
                && h.desired_plan.as_deref() == Some(id)
            {
                break;
            }
        }
        st.as_u16()
    };
    let run = async {
        let mut seen = vec![];
        {
            let _n = node(&this);
            assert_eq!(plan("p1", Phase::Start, &|n| n == 0).await, 202);
            seen.push(there());
        }
        {
            let _n = node(&old);
            let _conn = control.node_conn(&me, &Default::default()).await;
            // it takes over what runs before it could bring it back
            tokio::time::sleep(Duration::from_secs(4)).await;
            let id = docker(&["ps", "-q", "--filter", &label]);
            docker(&["kill", &id]);
            while docker(&["ps", "-q", "--filter", &label]).is_empty() {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            seen.push(there());
        }
        let _n = node(&this);
        let st = plan("p2", Phase::Stop, &|n| n == 2).await;
        seen.push(there());
        (st, seen)
    };
    let r = tokio::time::timeout(Duration::from_secs(240), run).await;
    for c in docker(&["ps", "-aq", "--filter", &label]).lines() {
        docker(&["rm", "-f", c]);
    }
    let _ = Command::new("docker").args(["rmi", &image]).output();
    docker(&["stop", &reg]);
    if !had_network {
        let _ = Command::new("docker")
            .args(["network", "rm", archaic_deploy_node::NETWORK])
            .output();
    }
    let _ = std::fs::remove_dir_all(dir);
    let (st, seen) = r.expect("both nodes did what they were told in time");
    println!("{this}: {st} {seen:#?}");
    let digits = container_spec(&d, None).unwrap().name;
    let plain = format!("archaic-deploy-{name}");
    assert_eq!(seen[0], [format!("{digits} running")]);
    assert_eq!(
        seen[1],
        [format!("{plain} running"), format!("{digits} exited")]
    );
    assert_eq!((st, &seen[2]), (202, &vec![format!("{plain} running")]));
}

/// The real thing for a change of a service in use: real containers, the real program, callers that go on calling and one call that
/// takes long. Not one is lost, and at the end the old container is gone. `ARCHAIC_NODE_BINARY` names another program.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Docker daemon with registry:2 and busybox"]
async fn a_change_in_use_loses_no_call() {
    use archaic_deploy_core::{Live, Placed, make_plan};
    use axum::body::Body;
    use axum::http::Request;
    use futures_util::StreamExt;
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let binary = std::env::var("ARCHAIC_NODE_BINARY")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_archaic-deploy-node").to_owned());
    let serve = r#"ENTRYPOINT ["sh", "-c", "echo $V >/www/v; exec httpd -f -p $0 -h /www"]"#;
    let page = [
        "sh",
        "-c",
        r#"mkdir -p /www/cgi-bin; echo '{"ok":true}' >/www/health; printf '#!/bin/sh\necho; sleep 8; cat /www/v\n' >/www/cgi-bin/slow; chmod +x /www/cgi-bin/slow"#,
    ];
    let (reg, registry, image) = pushed("in-use", &[serve], &page).await;
    let control = support::control().await;
    let dir = temp_dir("docker-real-in-use");
    let me = support::paired_state(&dir, &control);
    let fleet = format!("fleet-test-{}-use", std::process::id());
    let state = dir.join("control.json");
    let text = std::fs::read_to_string(&state).unwrap();
    std::fs::write(&state, text.replace("fleet-a", &fleet)).unwrap();
    let mut node = Command::new(&binary)
        .args([
            "run",
            "--allow-registry",
            &registry,
            "--heartbeat-secs",
            "1",
        ])
        .arg("--state-dir")
        .arg(&dir)
        .spawn()
        .unwrap();
    let name = format!("in-use-{}", std::process::id());
    let dep = |v: &str| -> Deployment {
        serde_json::from_value(serde_json::json!({
            "name": name, "service": "kraken", "image": image,
            "settings": {"gpu_memory_mib": 0, "args": [], "env": {"V": v}},
            "placement": {"host": "node1", "gpu": 0, "port": free_port(), "bind": "127.0.0.1", "cpu_only": true},
            "policy": "always_on",
        }))
        .unwrap()
    };
    // how far it has come: a slow round and a stuck one look the same from outside
    let since = std::time::Instant::now();
    let stage = |what: &str| eprintln!("{:>4} s: {what}", since.elapsed().as_secs());
    let run = async {
        let conn = Arc::new(control.node_conn(&me, &Default::default()).await);
        let q = Request::get("/node/v1/events").body(Body::empty()).unwrap();
        let res = conn.send(q).await.unwrap();
        let mut evs = Box::pin(archaic_deploy_fleet::sse_events(res.into_body(), 1 << 20));
        let call = {
            let (conn, name) = (conn.clone(), name.clone());
            async move |path: &str| {
                let q = Request::get(format!("/svc/{name}/{path}")).body(Body::empty());
                let res = match conn.send(q.unwrap()).await {
                    Ok(res) => res,
                    Err(e) => {
                        eprintln!("{:>4} s: a call is lost", since.elapsed().as_secs());
                        return (0, format!("{e:?}"));
                    }
                };
                let st = res.status().as_u16();
                let b = res.into_body().collect().await.map(|b| b.to_bytes());
                let b = b.map_or("cut".into(), |b| {
                    String::from_utf8_lossy(&b).trim().to_owned()
                });
                (st, b)
            }
        };
        let mut seen = vec![];
        let over = Arc::new(AtomicBool::new(false));
        let mut callers = vec![];
        let mut slow = None;
        for (id, d) in [("p1", dep("1")), ("p2", dep("2"))] {
            let placed = Placed {
                deployments: vec![d.clone()],
                budgets: vec![],
            };
            let host = HostName::try_new("node1").unwrap();
            let live = |c| Live::from_managed(host.clone(), c);
            let live: Vec<_> = seen.iter().map(live).collect();
            let (leases, none) = (Default::default(), Default::default());
            let plan = make_plan(&fleet, &placed, &live, Some(&leases), &none).unwrap();
            let a = NodeApply {
                plan_id: id.into(),
                plan_hash: "h".into(),
                actor: "test".into(),
                phase: Phase::Start,
                items: plan.items,
                deployments: vec![d],
                allow_moves: false,
                force_leases: false,
                proceed_without: Default::default(),
            };
            let q = Request::put("/node/v1/desired")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&a).unwrap()))
                .unwrap();
            assert_eq!(conn.send(q).await.unwrap().status(), 202);
            stage(&format!("{id} is taken"));
            while let Some(ev) = evs.next().await {
                if let NodeEvent::Heartbeat(h) = ev.unwrap()
                    && h.desired_plan.as_deref() == Some(id)
                    && h.containers.iter().any(|c| c.deployment.as_ref() == name)
                {
                    seen = h.containers;
                    stage(&format!("{id} is written down"));
                    break;
                }
            }
            if id == "p1" {
                for _ in 0..3 {
                    let (call, over) = (call.clone(), over.clone());
                    callers.push(tokio::spawn(async move {
                        let (mut all, mut longest) = (vec![], Duration::ZERO);
                        while !over.load(Ordering::SeqCst) {
                            let at = std::time::Instant::now();
                            all.push(call("v").await);
                            longest = at.elapsed().max(longest);
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        (all, longest)
                    }));
                }
                let call = call.clone();
                slow = Some(tokio::spawn(async move { call("cgi-bin/slow").await }));
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        // the heartbeats go on while the old one ends its call, and in the end one container is left
        let mut both = 0;
        while let Some(ev) = evs.next().await {
            if let NodeEvent::Heartbeat(h) = ev.unwrap() {
                match h.containers.len() {
                    1 => break,
                    _ => both += 1,
                }
            }
        }
        stage("one container is left");
        over.store(true, Ordering::SeqCst);
        let (mut all, mut longest) = (vec![], Duration::ZERO);
        for c in callers {
            let (some, long) = c.await.unwrap();
            all.extend(some);
            longest = long.max(longest);
        }
        eprintln!("the slowest of these calls took {longest:?}");
        (all, slow.unwrap().await.unwrap(), both, call("v").await)
    };
    // long enough for a disk that is made slow
    let r = tokio::time::timeout(Duration::from_secs(900), run).await;
    let _ = node.kill();
    let _ = node.wait();
    let label = format!("label={LABEL_FLEET}={fleet}");
    for c in docker(&["ps", "-aq", "--filter", &label]).lines() {
        docker(&["rm", "-f", c]);
    }
    let _ = Command::new("docker").args(["rmi", &image]).output();
    docker(&["stop", &reg]);
    let _ = std::fs::remove_dir_all(dir);
    let (all, slow, both, last) = r.expect("in time");
    let of = |v: &str| all.iter().filter(|a| **a == (200, v.to_owned())).count();
    let (one, two) = (of("1"), of("2"));
    let lost: Vec<_> = all
        .iter()
        .filter(|a| a.0 != 200 || a.1.len() != 1)
        .collect();
    println!(
        "{binary}: {one} calls to the old one, {two} to the new one, lost {}: {:?}; slow {slow:?}; {both} heartbeats with two",
        lost.len(),
        &lost[..lost.len().min(4)]
    );
    assert!(lost.is_empty() && one > 0 && two > 0);
    assert_eq!(slow, (200, "1".into()));
    assert_eq!(last, (200, "2".into()));
}
