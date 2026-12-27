//! A node that updates itself, with real containers: the node runs in a container of its own (host network, the daemon's socket, a
//! state folder), a small control in this process stands in for the gateway, and the machine's other containers are only the ones this
//! test makes. Each test names everything `selfup-<n>-...`.
//!
//! `cargo test -p archaic-deploy-node --test self_update -- --ignored`. Needs a Docker daemon with `registry:2`, `busybox` and
//! `gcr.io/distroless/cc-debian13` (what the node image is made from), and no privileged container.
mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archaic_deploy_core::types::HostName;
use archaic_deploy_fleet::wire::{
    Heartbeat, NodeEvent, SUCCESSOR_HEADER, TOKEN_HEADER, UPDATES_HEADER,
};
use archaic_deploy_fleet::{
    Accepted, HANDSHAKE_TIMEOUT, Identity, Limits, NodeConn, Pins, accept, pairing_server_config,
    pinned_server_config, serve_node, sse_events,
};
use archaic_deploy_node::ControlPin;
use archaic_deploy_node::state::save_pin;
use axum::body::Body;
use axum::http::Request;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::net::TcpListener;

/// What an image of a node says about itself: it follows another node, and which version it is.
const FOLLOWS: &str = "LABEL archaic-deploy.node.follows=1";

fn version_label() -> String {
    format!(
        "LABEL archaic-deploy.node.version={}",
        env!("CARGO_PKG_VERSION")
    )
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(args)
        .output()
        .expect("docker is not installed");
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn docker_try(args: &[&str]) -> Option<String> {
    let out = Command::new("docker").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn until<F: std::future::Future<Output = bool>>(
    what: &str,
    secs: u64,
    mut f: impl FnMut() -> F,
) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("{what}: not within {secs} s");
}

/// One tunnel of a node to the control.
#[derive(Clone)]
struct Tun {
    n: u64,
    /// `""` (as a node always did), `standby` or `charge`.
    kind: String,
    token: String,
    conn: NodeConn,
    last: Arc<Mutex<Option<Heartbeat>>>,
    beats: Arc<AtomicU32>,
    open: Arc<AtomicBool>,
}

/// The gateway's side, as far as updates go: it keeps every tunnel, takes the newest one that is no standby as the node's, and when
/// a standby successor shows the node's own containers it asks the old node to hand over.
struct Ctl {
    id: Identity,
    node: Identity,
    addr: std::net::SocketAddr,
    tuns: Arc<Mutex<Vec<Tun>>>,
    next: Arc<AtomicU64>,
    /// Ask for the handover when a standby successor looks right.
    auto: Arc<AtomicBool>,
    /// The control goes down at the moment it asked for a handover.
    drop_on_handover: Arc<AtomicBool>,
    asked: Arc<AtomicU32>,
    /// Say go when the node waits for the pause.
    go: Arc<AtomicBool>,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
}

impl Ctl {
    async fn new(node: Identity) -> Arc<Ctl> {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c = Arc::new(Ctl {
            id: Identity::generate("archaic-control"),
            node,
            addr: l.local_addr().unwrap(),
            tuns: Arc::default(),
            next: Arc::default(),
            auto: Arc::new(AtomicBool::new(true)),
            drop_on_handover: Arc::default(),
            asked: Arc::default(),
            go: Arc::new(AtomicBool::new(true)),
            tasks: Mutex::default(),
        });
        c.listen(l);
        c
    }

    fn listen(self: &Arc<Self>, l: TcpListener) {
        let me = self.clone();
        let t = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = l.accept().await else {
                    return;
                };
                let c = me.clone();
                let t = tokio::spawn(async move { c.connection(tcp).await });
                me.tasks.lock().unwrap().push(t.abort_handle());
            }
        });
        self.tasks.lock().unwrap().push(t.abort_handle());
    }

    /// The control is away for `secs` and then back on the same address: every tunnel is cut meanwhile.
    async fn away_for(self: &Arc<Self>, secs: u64) {
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        for t in self.tuns.lock().unwrap().drain(..) {
            t.open.store(false, Ordering::SeqCst);
        }
        tokio::time::sleep(Duration::from_secs(secs)).await;
        let l = loop {
            match TcpListener::bind(self.addr).await {
                Ok(l) => break l,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        self.listen(l);
    }

    /// The control goes down and comes back on the same address: every tunnel is cut.
    async fn restart(self: &Arc<Self>) {
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        for t in self.tuns.lock().unwrap().drain(..) {
            t.open.store(false, Ordering::SeqCst);
        }
        let l = loop {
            match TcpListener::bind(self.addr).await {
                Ok(l) => break l,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        self.listen(l);
    }

    async fn connection(self: Arc<Self>, tcp: tokio::net::TcpStream) {
        let pins = Pins::new();
        pins.set([self.node.fingerprint()]);
        let Ok(Accepted::Node(tls)) = accept(
            tcp,
            pinned_server_config(&self.id, pins),
            pairing_server_config(&self.id),
            HANDSHAKE_TIMEOUT,
        )
        .await
        else {
            return;
        };
        let Ok((_, conn)) = serve_node(tls, &Limits::default(), HANDSHAKE_TIMEOUT).await else {
            return;
        };
        let req = Request::get("/node/v1/events")
            .header(UPDATES_HEADER, "1")
            .body(Body::empty())
            .unwrap();
        let Ok(res) = conn.send(req).await else {
            return;
        };
        let kind = res
            .headers()
            .get(SUCCESSOR_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let token = res
            .headers()
            .get(TOKEN_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let t = Tun {
            token,
            n: self.next.fetch_add(1, Ordering::SeqCst),
            kind: kind.clone(),
            conn: conn.clone(),
            last: Arc::default(),
            beats: Arc::default(),
            open: Arc::new(AtomicBool::new(true)),
        };
        self.tuns.lock().unwrap().push(t.clone());
        let mut evs = Box::pin(sse_events(res.into_body(), 1 << 22));
        let mut asked = false;
        while let Some(Ok(ev)) = evs.next().await {
            let NodeEvent::Heartbeat(hb) = ev else {
                continue;
            };
            let pausing = hb
                .update
                .as_ref()
                .and_then(|u| u.now.as_ref())
                .is_some_and(|n| n.step == archaic_deploy_fleet::wire::UpdateStep::Pausing);
            *t.last.lock().unwrap() = Some(hb);
            if pausing && kind != "standby" && self.go.load(Ordering::SeqCst) {
                let (st, _) = t.call("POST", "/node/v1/go", None).await;
                eprintln!("control: go: {st}");
            }
            t.beats.fetch_add(1, Ordering::SeqCst);
            if kind == "standby" && !asked && self.ready_to_hand_over(&t) {
                asked = true;
                self.asked.fetch_add(1, Ordering::SeqCst);
                let old = self.primary().unwrap();
                let (st, _) = old
                    .call("POST", "/node/v1/handover", Some(json!({"token": t.token})))
                    .await;
                eprintln!("control: handover asked of tunnel {}: {st}", old.n);
                if self.drop_on_handover.load(Ordering::SeqCst) {
                    let c = self.clone();
                    tokio::spawn(async move { c.restart().await });
                    return;
                }
            }
        }
        t.open.store(false, Ordering::SeqCst);
    }

    /// The gateway's test for a successor: it has beaten twice, the node is up, and both see the same containers.
    fn ready_to_hand_over(&self, standby: &Tun) -> bool {
        let Some(old) = self.primary() else {
            return false;
        };
        let ids = |t: &Tun| {
            let hb = t.last.lock().unwrap();
            let mut v: Vec<_> = hb
                .iter()
                .flat_map(|h| h.containers.iter().map(|c| c.id.0.clone()))
                .collect();
            v.sort();
            v
        };
        self.auto.load(Ordering::SeqCst)
            && standby.beats.load(Ordering::SeqCst) >= 2
            && ids(&old) == ids(standby)
    }

    /// The tunnel the node's calls go to: the newest that is no standby and is open.
    fn primary(&self) -> Option<Tun> {
        let all = self.tuns.lock().unwrap();
        all.iter()
            .filter(|t| t.kind != "standby" && t.open.load(Ordering::SeqCst))
            .max_by_key(|t| t.n)
            .cloned()
    }

    fn standby(&self) -> Option<Tun> {
        let all = self.tuns.lock().unwrap();
        all.iter()
            .filter(|t| t.kind == "standby" && t.open.load(Ordering::SeqCst))
            .max_by_key(|t| t.n)
            .cloned()
    }

    fn kinds(&self) -> Vec<(u64, String, bool)> {
        let all = self.tuns.lock().unwrap();
        all.iter()
            .map(|t| (t.n, t.kind.clone(), t.open.load(Ordering::SeqCst)))
            .collect()
    }

    /// The last heartbeat of the node's own tunnel.
    fn beat(&self) -> Option<Heartbeat> {
        self.primary().and_then(|t| t.last.lock().unwrap().clone())
    }

    fn update_report(&self) -> Value {
        self.beat()
            .and_then(|b| b.update)
            .map_or(Value::Null, |u| serde_json::to_value(u).unwrap())
    }
}

impl Tun {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, String) {
        let mut b = Request::builder().method(method).uri(path);
        let body = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let res = match self.conn.send(b.body(body).unwrap()).await {
            Ok(r) => r,
            Err(e) => return (0, e.to_string()),
        };
        let st = res.status().as_u16();
        let bytes = axum::body::to_bytes(Body::new(res.into_body()), 1 << 20)
            .await
            .unwrap_or_default();
        (st, String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Everything one test makes, removed again at the end.
struct Rig {
    n: String,
    dir: PathBuf,
    state: PathBuf,
    registry: String,
    reg_container: String,
    ctl: Arc<Ctl>,
    fleet: String,
    images: Vec<String>,
}

impl Rig {
    async fn new(name: &str) -> Rig {
        let n = format!("selfup-{}-{name}", std::process::id());
        let dir = std::env::temp_dir().join(&n);
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let me = Identity::generate("node1");
        me.save(&state, "node").unwrap();
        let ctl = Ctl::new(me).await;
        let fleet = format!("{n}-fleet");
        save_pin(
            &state,
            &ControlPin {
                control: ctl.addr.to_string(),
                control_fp: ctl.id.fingerprint(),
                control_next_fp: None,
                node: HostName::try_new("node1".to_string()).unwrap(),
                fleet: fleet.clone(),
            },
        )
        .unwrap();
        let reg_container = format!("{n}-registry");
        docker(&[
            "run",
            "-d",
            "--rm",
            "--name",
            &reg_container,
            "-p",
            "127.0.0.1::5000",
            "registry:2",
        ]);
        let port = docker(&["port", &reg_container, "5000"]);
        let registry = format!("127.0.0.1:{}", port.rsplit_once(':').unwrap().1);
        Rig {
            n,
            dir,
            state,
            registry,
            reg_container,
            ctl,
            fleet,
            images: vec![],
        }
    }

    /// An image made from `base`, with `changes` (Dockerfile lines), pushed: its name by digest.
    async fn image(
        &mut self,
        repo: &str,
        base: &str,
        files: &[(&Path, &str)],
        changes: &[&str],
    ) -> String {
        let made = docker(&["create", base, "true"]);
        for (from, to) in files {
            docker(&["cp", from.to_str().unwrap(), &format!("{made}:{to}")]);
        }
        let tag = format!("{}/{repo}:{}", self.registry, self.images.len());
        let mut commit = vec!["commit"];
        for c in changes {
            commit.extend(["--change", c]);
        }
        commit.extend([made.as_str(), tag.as_str()]);
        docker(&commit);
        docker(&["rm", &made]);
        let mut out = String::new();
        for _ in 0..50 {
            if let Some(o) = docker_try(&["push", &tag]) {
                out = o;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let digest = out
            .split_whitespace()
            .find(|w| w.starts_with("sha256:"))
            .expect("push names the digest")
            .to_string();
        self.images.push(tag);
        format!("{}/{repo}@{digest}", self.registry)
    }

    /// The node's image: the program of this build on the base the real image uses; `mark` makes the digest another one.
    async fn node_image(&mut self, mark: &str) -> String {
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_archaic-deploy-node"));
        let label = format!("LABEL selfup.mark={mark}");
        let (follows, version) = (FOLLOWS, version_label());
        let entry = r#"ENTRYPOINT ["/archaic-deploy-node"]"#;
        self.image(
            "archaic/deploy-node",
            "gcr.io/distroless/cc-debian13",
            &[(&bin, "/archaic-deploy-node")],
            &[&label, follows, &version, entry],
        )
        .await
    }

    /// Runs the node in a container named `<n>-node`.
    fn run_node(
        &self,
        image: &str,
        restart: Option<&str>,
        extra_args: &[&str],
        extra_docker: &[&str],
    ) {
        let name = format!("{}-node", self.n);
        let state = self.state.to_str().unwrap();
        let mounts = format!("{state}:{state}");
        let net = format!("{}-net", self.n);
        let mut a = vec![
            "run",
            "-d",
            "--name",
            &name,
            "--network",
            "host",
            "-v",
            "/var/run/docker.sock:/var/run/docker.sock",
            "-v",
            &mounts,
        ];
        let env = format!("ARCHAIC_NODE_STATE_DIR={state}");
        let netenv = format!("ARCHAIC_NODE_NETWORK={net}");
        a.extend(["-e", &env, "-e", &netenv]);
        if let Some(r) = restart {
            a.extend(["--restart", r]);
        }
        a.extend(extra_docker);
        a.push(image);
        a.extend([
            "run",
            "--allow-registry",
            &self.registry,
            "--heartbeat-secs",
            "1",
        ]);
        a.extend(extra_args);
        docker(&a);
    }

    fn node(&self) -> String {
        format!("{}-node", self.n)
    }

    /// The containers of the node's kind, with their state: `(name, status)`.
    fn node_containers(&self) -> Vec<(String, String)> {
        let f = format!("name={}-node", self.n);
        let out = docker(&[
            "ps",
            "-a",
            "--filter",
            &f,
            "--format",
            "{{.Names}} {{.State}}",
        ]);
        out.lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    fn running_nodes(&self) -> Vec<String> {
        self.node_containers()
            .into_iter()
            .filter(|(_, s)| s == "running")
            .map(|c| c.0)
            .collect()
    }

    /// The service image and a deployment of it, started through the node: it answers `/health`, and `/cgi-bin/slow` after 20 s.
    async fn service(&mut self) -> (String, String) {
        let page = self.dir.join("slow");
        std::fs::write(
            &page,
            "#!/bin/sh\nsleep 20\necho 'Content-type: text/plain'\necho\necho done\n",
        )
        .unwrap();
        std::fs::set_permissions(&page, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let health = self.dir.join("health");
        std::fs::write(&health, "{\"ok\":true}").unwrap();
        let serve = r#"ENTRYPOINT ["sh", "-c", "exec httpd -f -p $0 -h /www"]"#;
        let made = docker(&["create", "busybox", "mkdir", "-p", "/www/cgi-bin"]);
        docker(&["start", "-a", &made]);
        docker(&[
            "cp",
            health.to_str().unwrap(),
            &format!("{made}:/www/health"),
        ]);
        docker(&[
            "cp",
            page.to_str().unwrap(),
            &format!("{made}:/www/cgi-bin/slow"),
        ]);
        let tag = format!("{}/archaic/svc:0", self.registry);
        docker(&["commit", "--change", serve, &made, &tag]);
        docker(&["rm", &made]);
        let mut out = String::new();
        for _ in 0..50 {
            if let Some(o) = docker_try(&["push", &tag]) {
                out = o;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let digest = out
            .split_whitespace()
            .find(|w| w.starts_with("sha256:"))
            .unwrap()
            .to_string();
        self.images.push(tag);
        let image = format!("{}/archaic/svc@{digest}", self.registry);
        let name = self.n.replace("selfup-", "selfup");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let d = json!({
            "name": name, "service": "kraken", "image": image,
            "settings": {"gpu_memory_mib": 0},
            "placement": {"host": "node1", "gpu": 0, "port": port, "bind": "127.0.0.1", "cpu_only": true},
            "policy": "always_on",
        });
        let apply = json!({
            "plan_id": "p1", "plan_hash": "h", "actor": "test", "phase": "start",
            "items": [{"name": name, "action": "create", "host": "node1", "from": null, "to": d["placement"], "container": null, "leases": null, "reason": "new"}],
            "deployments": [d], "allow_moves": false, "force_leases": false
        });
        let t = self.ctl.primary().unwrap();
        let (st, body) = t.call("PUT", "/node/v1/desired", Some(apply)).await;
        assert_eq!(st, 202, "{body}");
        let ctl = self.ctl.clone();
        let want = name.clone();
        until("the service is ready", 120, || {
            let (ctl, want) = (ctl.clone(), want.clone());
            async move {
                let ready = ctl.beat().map(|b| {
                    b.statuses
                        .iter()
                        .any(|s| s.name.as_ref() == want && format!("{:?}", s.state) == "Ready")
                });
                ready == Some(true)
            }
        })
        .await;
        (
            name,
            format!("archaic-deploy-{}", self.n.replace("selfup-", "selfup")),
        )
    }

    /// Where `docker ps` finds the service's container: its id and start time, which must not change.
    fn service_state(&self, name: &str) -> (String, String) {
        let f = format!("label=archaic-deploy.deployment={name}");
        let id = docker(&["ps", "-aq", "--no-trunc", "--filter", &f]);
        assert_eq!(id.lines().count(), 1, "one container of {name}: {id}");
        (
            id.clone(),
            docker(&["inspect", "-f", "{{.State.StartedAt}}", &id]),
        )
    }

    /// A file of the state folder, which the node's container made for root alone.
    fn state_file(&self, name: &str) -> Option<String> {
        let mount = format!("{}:/s:ro", self.state.display());
        docker_try(&[
            "run",
            "--rm",
            "-v",
            &mount,
            "busybox",
            "cat",
            &format!("/s/{name}"),
        ])
    }

    fn record(&self) -> Value {
        let text = self.state_file("update.json");
        text.and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null)
    }

    async fn update(&self, body: Value) -> (u16, Value) {
        let t = self.ctl.primary().expect("no node connected");
        let (st, text) = t.call("POST", "/node/v1/update", Some(body)).await;
        (
            st,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn connected(&self) {
        let ctl = self.ctl.clone();
        until("the node connects", 60, || {
            let ctl = ctl.clone();
            async move { ctl.beat().is_some() }
        })
        .await;
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // the node itself first, or it makes another one while the rest goes; then whatever is left, twice
        let svc = format!(
            "name=archaic-deploy-{}",
            self.n.replace("selfup-", "selfup")
        );
        let filters = [
            format!("name={}-node", self.n),
            format!("name={}", self.n),
            format!("label=archaic-deploy.fleet={}", self.fleet),
            svc,
        ];
        for _ in 0..2 {
            for f in &filters {
                let ids = docker_try(&["ps", "-aq", "--filter", f]).unwrap_or_default();
                for id in ids.lines() {
                    let _ = Command::new("docker").args(["rm", "-f", id]).output();
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.reg_container])
            .output();
        // the service network that the node made for this rig, and its closed twin
        for net in [format!("{}-net", self.n), format!("{}-net-closed", self.n)] {
            let _ = Command::new("docker")
                .args(["network", "rm", &net])
                .output();
        }
        for i in &self.images {
            let _ = Command::new("docker").args(["rmi", i]).output();
        }
        // what the node's container wrote there is root's
        let mount = format!("{}:/d", self.dir.display());
        let _ = Command::new("docker")
            .args([
                "run", "--rm", "-v", &mount, "busybox", "rm", "-rf", "/d/state",
            ])
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn flags(accept: u32, prove: u32) -> Vec<String> {
    [
        "--update-accept-secs".to_string(),
        accept.to_string(),
        "--update-take-secs".into(),
        "30".into(),
        "--update-calls-secs".into(),
        "60".into(),
        "--update-prove-secs".into(),
        prove.to_string(),
    ]
    .into()
}

fn node_with(r: &Rig, image: &str, accept: u32, prove: u32) {
    let f = flags(accept, prove);
    let f: Vec<&str> = f.iter().map(String::as_str).collect();
    r.run_node(image, Some("unless-stopped"), &f, &[]);
}

fn last(v: &Value) -> Value {
    v["last"].clone()
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn a_good_update_answers_the_call_that_runs_through_the_old_node_in_full() {
    let mut r = Rig::new("good").await;
    let (a, b) = (r.node_image("a").await, r.node_image("b").await);
    node_with(&r, &a, 120, 6);
    r.connected().await;
    let (svc, _) = r.service().await;
    let model = r.service_state(&svc);
    let old = r.ctl.primary().unwrap();
    // a call of 20 seconds, begun on the old node's tunnel before anything changes
    let slow = {
        let (t, s) = (old.clone(), svc.clone());
        tokio::spawn(async move { t.call("GET", &format!("/svc/{s}/cgi-bin/slow"), None).await })
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (st, body) = r.update(json!({"image": b})).await;
    assert_eq!(st, 202, "{body}");
    let ctl = r.ctl.clone();
    until("the new node is the node's", 120, || {
        let ctl = ctl.clone();
        async move {
            ctl.primary()
                .is_some_and(|p| p.kind == "charge" && p.last.lock().unwrap().is_some())
        }
    })
    .await;
    // the new node answers at once: it sees the service the old node started
    let new = r.ctl.primary().unwrap();
    let (st, text) = new.call("GET", &format!("/svc/{svc}/health"), None).await;
    assert_eq!(
        (st, text.as_str()),
        (200, "{\"ok\":true}"),
        "{:?}",
        r.ctl.kinds()
    );
    // the old node refuses what would change the machine
    let (st, _) = old.call("PUT", "/node/v1/desired", Some(json!({}))).await;
    assert!([409, 503, 422, 400, 415].contains(&st), "{st}");
    // and finishes the call that runs through it
    let (st, text) = slow.await.unwrap();
    assert_eq!(st, 200, "{text}");
    assert_eq!(text.trim(), "done");
    assert_eq!(r.service_state(&svc), model, "the service was not touched");
    // the old node is stopped, not removed, once the new one has proved itself
    let rr = &r;
    until("the old node is stopped", 60, || async move {
        rr.node_containers()
            .iter()
            .filter(|(_, s)| s == "exited")
            .count()
            == 1
            && rr.running_nodes().len() == 1
    })
    .await;
    let rec = r.record();
    assert_eq!(rec["last"]["ok"], true, "{rec}");
    assert!(rec["attempt"].is_null());
    assert_eq!(rec["stopped"].as_str().map(str::len), Some(64));
    let ctl = r.ctl.clone();
    until("the new node reports it", 20, || {
        let ctl = ctl.clone();
        async move { last(&ctl.update_report())["ok"] == true }
    })
    .await;
    assert_eq!(r.service_state(&svc), model);
    let (st, text) = r
        .ctl
        .primary()
        .unwrap()
        .call("GET", &format!("/svc/{svc}/health"), None)
        .await;
    assert_eq!((st, text.as_str()), (200, "{\"ok\":true}"));
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn a_new_image_that_never_starts_or_ends_at_once_changes_nothing() {
    let mut r = Rig::new("never").await;
    let a = r.node_image("a").await;
    // no such program, and one that says something and ends
    let none = r
        .image(
            "archaic/deploy-node",
            "gcr.io/distroless/cc-debian13",
            &[],
            &[FOLLOWS, &version_label(), r#"ENTRYPOINT ["/nonexistent"]"#],
        )
        .await;
    let ends = r
        .image(
            "archaic/deploy-node",
            "busybox",
            &[],
            &[
                FOLLOWS,
                &version_label(),
                r#"ENTRYPOINT ["sh", "-c", "echo no good; exit 3"]"#,
            ],
        )
        .await;
    node_with(&r, &a, 60, 6);
    r.connected().await;
    let (svc, _) = r.service().await;
    let model = r.service_state(&svc);
    let was = docker(&["inspect", "-f", "{{.Id}} {{.State.StartedAt}}", &r.node()]);
    for (image, why) in [(none, "did not start"), (ends, "no good")] {
        let (st, body) = r.update(json!({"image": image})).await;
        assert_eq!(st, 202, "{body}");
        let ctl = r.ctl.clone();
        until("the failure is reported", 60, || {
            let (ctl, image) = (ctl.clone(), image.clone());
            async move {
                let r = ctl.update_report();
                r["last"]["image"] == image && r["last"]["ok"] == false && r["now"].is_null()
            }
        })
        .await;
        let report = r.ctl.update_report();
        let reason = report["last"]["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        assert_eq!(report["last"]["image"], image);
        // no new container is left, and the old node is the one that was
        assert_eq!(r.node_containers().len(), 1, "{:?}", r.node_containers());
        assert_eq!(
            docker(&["inspect", "-f", "{{.Id}} {{.State.StartedAt}}", &r.node()]),
            was
        );
        assert_eq!(r.service_state(&svc), model);
        // not tried again and again: only when somebody says so
        let (st, body) = r.update(json!({"image": image})).await;
        assert_eq!(
            (st, body["code"].as_str()),
            (409, Some("failed_before")),
            "{body}"
        );
    }
    assert_eq!(
        r.ctl.kinds().iter().filter(|k| !k.1.is_empty()).count(),
        0,
        "no successor ever reached the control"
    );
    let (st, _) = r
        .update(json!({"image": r.update_report_image(), "retry": true}))
        .await;
    assert_eq!(st, 202);
}

impl Rig {
    /// The image of the last failed update.
    fn update_report_image(&self) -> String {
        self.ctl.update_report()["last"]["image"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn a_new_node_that_starts_but_is_not_accepted_is_removed_and_the_old_one_goes_on() {
    let mut r = Rig::new("unaccepted").await;
    let a = r.node_image("a").await;
    let quiet = r
        .image(
            "archaic/deploy-node",
            "busybox",
            &[],
            &[
                FOLLOWS,
                &version_label(),
                r#"ENTRYPOINT ["sh", "-c", "sleep 3600"]"#,
            ],
        )
        .await;
    node_with(&r, &a, 8, 6);
    r.connected().await;
    let (svc, _) = r.service().await;
    let model = r.service_state(&svc);
    let (st, body) = r.update(json!({"image": quiet})).await;
    assert_eq!(st, 202, "{body}");
    let rr = &r;
    until("the new node is made", 30, || async move {
        rr.node_containers().len() == 2
    })
    .await;
    let ctl = r.ctl.clone();
    until("it is given up", 120, || {
        let ctl = ctl.clone();
        async move { ctl.update_report()["last"]["ok"] == false }
    })
    .await;
    let reason = r.ctl.update_report()["last"]["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        reason.contains("not accepted by the control within 8 s"),
        "{reason}"
    );
    assert_eq!(r.node_containers().len(), 1);
    assert_eq!(r.running_nodes(), [r.node()]);
    // the old node served all the time
    let (st, text) = r
        .ctl
        .primary()
        .unwrap()
        .call("GET", &format!("/svc/{svc}/health"), None)
        .await;
    assert_eq!((st, text.as_str()), (200, "{\"ok\":true}"));
    assert_eq!(r.service_state(&svc), model);
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn a_new_node_that_dies_after_the_handover_leaves_one_node_in_charge_a_minute_later() {
    let mut r = Rig::new("dies").await;
    let (a, b) = (r.node_image("a").await, r.node_image("b").await);
    node_with(&r, &a, 120, 120);
    r.connected().await;
    let (svc, _) = r.service().await;
    let model = r.service_state(&svc);
    let (st, body) = r.update(json!({"image": b})).await;
    assert_eq!(st, 202, "{body}");
    let ctl = r.ctl.clone();
    until("the new node is in charge", 120, || {
        let ctl = ctl.clone();
        async move {
            ctl.primary()
                .is_some_and(|p| p.kind == "charge" && p.last.lock().unwrap().is_some())
        }
    })
    .await;
    let new = r
        .running_nodes()
        .into_iter()
        .find(|n| *n != r.node())
        .expect("a new node runs");
    let before = r.ctl.kinds().len();
    docker(&["kill", &new]);
    // `docker kill` is no crash: Docker does not restart it. Nobody holds the charge, and after 30 s of that the old node, which has
    // stood by idle, starts afresh, takes the charge and writes the attempt off. (A crash that Docker does restart is its restart
    // policy's, and the restarted node takes the charge again, as a standby does.)
    let end = Instant::now() + Duration::from_secs(150);
    loop {
        let back = r.ctl.kinds().len() > before
            && r.ctl
                .primary()
                .is_some_and(|p| p.open.load(Ordering::SeqCst) && p.n as usize >= before);
        if back {
            break;
        }
        assert!(
            Instant::now() < end,
            "nobody took the charge: {:?} {:?}",
            r.ctl.kinds(),
            r.node_containers()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let open: Vec<_> = r
        .ctl
        .kinds()
        .into_iter()
        .filter(|k| k.2 && k.1 != "standby")
        .collect();
    assert_eq!(open.len(), 1, "exactly one node is the node's: {open:?}");
    assert_eq!(r.service_state(&svc), model);
    let (st, text) = r
        .ctl
        .primary()
        .unwrap()
        .call("GET", &format!("/svc/{svc}/health"), None)
        .await;
    assert_eq!((st, text.as_str()), (200, "{\"ok\":true}"));
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn the_control_going_down_in_the_middle_does_not_stop_the_update() {
    for at in ["before", "at"] {
        let mut r = Rig::new(&format!("down-{at}")).await;
        let (a, b) = (r.node_image("a").await, r.node_image("b").await);
        node_with(&r, &a, 120, 6);
        r.connected().await;
        let (svc, _) = r.service().await;
        let model = r.service_state(&svc);
        if at == "before" {
            r.ctl.auto.store(false, Ordering::SeqCst);
        } else {
            r.ctl.drop_on_handover.store(true, Ordering::SeqCst);
        }
        let (st, body) = r.update(json!({"image": b})).await;
        assert_eq!(st, 202, "{body}");
        if at == "before" {
            let ctl = r.ctl.clone();
            until("the new node stands by", 60, || {
                let ctl = ctl.clone();
                async move {
                    ctl.standby()
                        .is_some_and(|s| s.beats.load(Ordering::SeqCst) >= 2)
                }
            })
            .await;
            r.ctl.restart().await;
            r.ctl.auto.store(true, Ordering::SeqCst);
        }
        let ctl = r.ctl.clone();
        until("the new node is the node's", 180, || {
            let ctl = ctl.clone();
            async move {
                ctl.primary()
                    .is_some_and(|p| p.kind == "charge" && p.last.lock().unwrap().is_some())
            }
        })
        .await;
        let rr = &r;
        until("the old node is stopped", 90, || async move {
            rr.running_nodes().len() == 1 && rr.node_containers().len() == 2
        })
        .await;
        assert_eq!(r.record()["last"]["ok"], true, "{at}: {}", r.record());
        assert_eq!(r.service_state(&svc), model, "{at}");
        let (st, text) = r
            .ctl
            .primary()
            .unwrap()
            .call("GET", &format!("/svc/{svc}/health"), None)
            .await;
        assert_eq!((st, text.as_str()), (200, "{\"ok\":true}"), "{at}");
    }
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn the_old_node_killed_in_the_middle_leaves_one_in_charge() {
    let mut r = Rig::new("killed").await;
    let (a, b) = (r.node_image("a").await, r.node_image("b").await);
    node_with(&r, &a, 120, 6);
    r.connected().await;
    let (svc, _) = r.service().await;
    let model = r.service_state(&svc);
    r.ctl.auto.store(false, Ordering::SeqCst);
    let (st, body) = r.update(json!({"image": b})).await;
    assert_eq!(st, 202, "{body}");
    let ctl = r.ctl.clone();
    until("the new node stands by", 60, || {
        let ctl = ctl.clone();
        async move {
            ctl.standby()
                .is_some_and(|s| s.beats.load(Ordering::SeqCst) >= 2)
        }
    })
    .await;
    // only the token that the old node made for this handover opens it; time and the lack of the old node open nothing
    let old = r.ctl.primary().unwrap();
    for bad in ["", "0000", "0123456789abcdef0123456789abcdef"] {
        let (st, v) = old
            .call("POST", "/node/v1/handover", Some(json!({"token": bad})))
            .await;
        assert_eq!(st, 403, "{v}");
    }
    let sb = r.ctl.standby().unwrap();
    assert_eq!(sb.token.len(), 32);
    // the standby answers the calls that are given to it, as a node does, and only those of the services it sees running
    let (st, text) = sb.call("GET", &format!("/svc/{svc}/health"), None).await;
    assert_eq!((st, text.as_str()), (200, "{\"ok\":true}"), "{text}");
    let (st, _) = sb.call("GET", "/svc/nothing-here/health", None).await;
    assert_eq!(st, 503);
    let (st, _) = sb.call("PUT", "/node/v1/desired", Some(json!({}))).await;
    assert_eq!(st, 404, "the standby has no other route");
    // the token is in the state folder, mode 600, and not in the new container's environment
    let new = r
        .node_containers()
        .into_iter()
        .find(|(n, _)| *n != r.node())
        .unwrap()
        .0;
    assert!(!docker(&["inspect", "-f", "{{.Config.Env}}", &new]).contains(&sb.token));
    let mount = format!("{}:/s:ro", r.state.display());
    let mode = docker(&[
        "run",
        "--rm",
        "-v",
        &mount,
        "busybox",
        "stat",
        "-c",
        "%a",
        "/s/update.json",
    ]);
    assert_eq!(mode, "600");
    assert!(r.state_file("update.json").unwrap().contains(&sb.token));
    assert!(
        r.ctl.standby().is_some() && r.ctl.kinds().iter().all(|k| k.1 != "charge"),
        "a standby is not promoted by waiting"
    );
    docker(&["kill", &r.node()]);
    r.ctl.auto.store(true, Ordering::SeqCst);
    // whichever of the two gets the charge: one runs the node, the update ends well, and nothing happened to the service
    let rr = &r;
    until("one node is left", 180, || async move {
        rr.running_nodes().len() == 1 && rr.record()["last"]["ok"] == true
    })
    .await;
    let ctl = r.ctl.clone();
    until("it is the node's", 60, || {
        let ctl = ctl.clone();
        async move {
            ctl.primary()
                .is_some_and(|p| p.last.lock().unwrap().is_some())
        }
    })
    .await;
    assert_eq!(r.service_state(&svc), model);
    assert_eq!(
        r.running_nodes(),
        [r.node_containers()
            .iter()
            .find(|(n, _)| *n != r.node())
            .unwrap()
            .0
            .clone()]
    );
    let (st, text) = r
        .ctl
        .primary()
        .unwrap()
        .call("GET", &format!("/svc/{svc}/health"), None)
        .await;
    assert_eq!((st, text.as_str()), (200, "{\"ok\":true}"));
}

#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn what_the_node_does_not_allow_is_refused() {
    let mut r = Rig::new("refused").await;
    let a = r.node_image("a").await;
    node_with(&r, &a, 60, 6);
    r.connected().await;
    let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let reg = r.registry.clone();
    let cases = [
        (
            json!({"image": format!("other.test/archaic/deploy-node@{digest}")}),
            422,
            "other_registry",
        ),
        (
            json!({"image": format!("{reg}/archaic/other@{digest}")}),
            422,
            "other_repository",
        ),
        (
            json!({"image": format!("{reg}/archaic/deploy-node:latest")}),
            422,
            "not_by_digest",
        ),
        (
            json!({"image": format!("{reg}/archaic/deploy-node@sha256:abc")}),
            422,
            "not_by_digest",
        ),
        (
            json!({"image": format!("{reg}/archaic/deploy-node@{digest}"), "version": "0.0.1"}),
            422,
            "older",
        ),
        (json!({"image": a.clone()}), 409, "same_image"),
    ];
    for (body, status, code) in cases {
        let (st, v) = r.update(body.clone()).await;
        assert_eq!(
            (st, v["code"].as_str()),
            (status, Some(code)),
            "{body}: {v}"
        );
    }
    assert_eq!(r.node_containers().len(), 1, "nothing was made");
    // an older version, when somebody says by name that it is wanted, goes past that check (and then fails to be pulled)
    let (st, v) = r.update(json!({"image": format!("{reg}/archaic/deploy-node@{digest}"), "version": "0.0.1", "allow_older": true})).await;
    assert_eq!(st, 202, "{v}");

    // the image is not in the registry: that is no fault of the image, so it is said to be transient and is not held against it
    let ctl = r.ctl.clone();
    until("the pull fails", 120, || {
        let ctl = ctl.clone();
        async move { ctl.update_report()["last"]["ok"] == false }
    })
    .await;
    assert_eq!(r.ctl.update_report()["last"]["transient"], true);
    let (st, v) = r
        .update(json!({"image": format!("{reg}/archaic/deploy-node@{digest}")}))
        .await;
    assert_eq!(st, 202, "asked again at once: {v}");

    // an image that does not say it can follow another node, or is not the version the control named, is never made into a node
    let unlabeled = r
        .image(
            "archaic/deploy-node",
            "busybox",
            &[],
            &[r#"ENTRYPOINT ["sleep", "3600"]"#],
        )
        .await;
    let wrong = r
        .image(
            "archaic/deploy-node",
            "busybox",
            &[],
            &[
                FOLLOWS,
                "LABEL archaic-deploy.node.version=0.0.1",
                r#"ENTRYPOINT ["sleep", "3600"]"#,
            ],
        )
        .await;
    for (image, version, why) in [
        (&unlabeled, None, "does not say that it can follow"),
        (&wrong, Some("9.9.9"), "and the control named 9.9.9"),
    ] {
        let (st, v) = r.update(json!({"image": image, "version": version})).await;
        assert_eq!(st, 202, "{v}");
        let ctl = r.ctl.clone();
        until("it is refused", 60, || {
            let (ctl, image) = (ctl.clone(), image.clone());
            async move {
                let l = ctl.update_report()["last"].clone();
                l["image"] == image && l["ok"] == false
            }
        })
        .await;
        let reason = r.ctl.update_report()["last"]["reason"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(reason.contains(why), "{reason}");
        assert_eq!(r.node_containers().len(), 1, "nothing was made of it");
    }

    // switched off in the node's own settings; and without a restart policy; and under compose
    let off = |why: &str, restart: Option<&str>, args: &[&str], extra: &[&str], same: &Rig| {
        same.run_node(&a, restart, args, extra);
        why.to_string()
    };
    let mut cases: Vec<(String, &str)> = vec![];
    for (i, (restart, args, extra, find)) in [
        (
            Some("unless-stopped"),
            vec!["--no-self-update"],
            vec![],
            "switched off in this node's settings",
        ),
        (None, vec![], vec![], "no restart policy"),
        (
            Some("unless-stopped"),
            vec![],
            vec!["--label", "com.docker.compose.project=selfup"],
            "compose",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut other = Rig::new(&format!("refused-off{i}")).await;
        other.images.push(String::new());
        other.registry = r.registry.clone();
        // the same registry and image; its own control and state
        let why = off(find, restart, &args, &extra, &other);
        cases.push((why, "x"));
        let ctl = other.ctl.clone();
        until("it connects", 60, || {
            let ctl = ctl.clone();
            async move { ctl.beat().is_some() }
        })
        .await;
        let report = other.ctl.update_report();
        let text = report["off"].as_str().unwrap_or_default().to_string();
        assert!(text.contains(find), "{text}");
        let (st, v) = other.update(json!({"image": a})).await;
        assert_eq!((st, v["code"].as_str()), (403, Some("updates_off")), "{v}");
    }
}

/// The machine goes down in the middle of the proving period and its containers start again in either order: whichever comes up
/// first has the charge, the other waits or is written off, and the service containers are never touched.
#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn a_restart_of_the_machine_in_either_order_leaves_one_in_charge() {
    for new_first in [false, true] {
        let mut r = Rig::new(&format!("reboot-{new_first}")).await;
        let (a, b) = (r.node_image("a").await, r.node_image("b").await);
        node_with(&r, &a, 120, 600);
        r.connected().await;
        let (svc, _) = r.service().await;
        let model = r.service_state(&svc);
        let (st, body) = r.update(json!({"image": b})).await;
        assert_eq!(st, 202, "{body}");
        let ctl = r.ctl.clone();
        until("the new node is in charge", 120, || {
            let ctl = ctl.clone();
            async move {
                ctl.primary()
                    .is_some_and(|p| p.kind == "charge" && p.last.lock().unwrap().is_some())
            }
        })
        .await;
        let old = r.node();
        let new = r
            .running_nodes()
            .into_iter()
            .find(|n| *n != old)
            .expect("a new node runs");
        // the machine stops: nothing restarts by itself while it is down
        for c in [&old, &new] {
            docker(&["update", "--restart", "no", c]);
        }
        docker(&["kill", &old, &new]);
        r.ctl.restart().await;
        for c in [&old, &new] {
            docker(&["update", "--restart", "unless-stopped", c]);
        }
        let order = if new_first {
            [&new, &old]
        } else {
            [&old, &new]
        };
        for c in order {
            // the one that comes up first may have written the other off and removed it by the time its turn comes
            let _ = docker_try(&["start", c]);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let ctl = r.ctl.clone();
        until("a node is the node's", 120, || {
            let ctl = ctl.clone();
            async move {
                ctl.primary()
                    .is_some_and(|p| p.last.lock().unwrap().is_some())
            }
        })
        .await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        let open: Vec<_> = r
            .ctl
            .kinds()
            .into_iter()
            .filter(|k| k.2 && k.1 != "standby")
            .collect();
        assert_eq!(open.len(), 1, "new_first={new_first}: {open:?}");
        assert_eq!(r.service_state(&svc), model, "new_first={new_first}");
        let t = r.ctl.primary().unwrap();
        let (st, text) = t.call("GET", &format!("/svc/{svc}/health"), None).await;
        assert_eq!(
            (st, text.as_str()),
            (200, "{\"ok\":true}"),
            "new_first={new_first}"
        );
        // the one that was first is in charge: the old one wrote the other off, or the new one went on proving
        let rec = r.record();
        if new_first {
            assert!(rec["attempt"]["step"] == "proving", "{rec}");
        } else {
            assert_eq!(rec["last"]["ok"], false, "{rec}");
        }
    }
}

/// The pause: the node waits for the control's go before it makes the new container, holds itself still while it lasts (an apply, a
/// start or a stop is a 409 with a plain sentence, reading and the calls through it go on), and without the go it does not begin.
#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn the_node_is_held_still_while_the_pause_lasts_and_waits_for_the_go() {
    let mut r = Rig::new("pause").await;
    let (a, b) = (r.node_image("a").await, r.node_image("b").await);
    node_with(&r, &a, 120, 6);
    r.connected().await;
    let (svc, _) = r.service().await;
    let model = r.service_state(&svc);

    // without the go the pause does not begin: nothing is made, and the failure is nobody's fault
    r.ctl.go.store(false, Ordering::SeqCst);
    let (st, body) = r.update(json!({"image": b})).await;
    assert_eq!(st, 202, "{body}");
    let ctl = r.ctl.clone();
    until("it waits for the go", 30, || {
        let ctl = ctl.clone();
        async move { ctl.update_report()["now"]["step"] == "pausing" }
    })
    .await;
    assert_eq!(
        r.node_containers().len(),
        1,
        "nothing is made before the go"
    );
    let t = r.ctl.primary().unwrap();
    let (st, _) = t.call("PUT", "/node/v1/desired", Some(json!({}))).await;
    assert_ne!(
        st, 409,
        "not held yet: the pull and the wait disturb nobody"
    );
    let ctl = r.ctl.clone();
    until("it gives up", 120, || {
        let ctl = ctl.clone();
        async move { ctl.update_report()["last"]["ok"] == false }
    })
    .await;
    let last = r.ctl.update_report()["last"].clone();
    assert_eq!(last["transient"], true, "{last}");
    assert!(
        last["reason"]
            .as_str()
            .unwrap()
            .contains("did not say that the pause is on")
    );

    // with the go: held until the new node has the charge
    r.ctl.go.store(true, Ordering::SeqCst);
    r.ctl.auto.store(false, Ordering::SeqCst);
    let (st, body) = r.update(json!({"image": b})).await;
    assert_eq!(st, 202, "{body}");
    let ctl = r.ctl.clone();
    until("the pause is on", 60, || {
        let ctl = ctl.clone();
        async move { ctl.update_report()["now"]["step"] == "starting" }
    })
    .await;
    let t = r.ctl.primary().unwrap();
    for (m, path, body) in [
        ("PUT", "/node/v1/desired".to_string(), Some(json!({}))),
        ("POST", format!("/node/v1/deployments/{svc}/stop"), None),
        ("POST", format!("/node/v1/deployments/{svc}/start"), None),
        ("DELETE", format!("/node/v1/deployments/{svc}"), None),
    ] {
        let (st, text) = t.call(m, &path, body).await;
        assert_eq!(st, 409, "{m} {path}: {text}");
        assert!(
            text.contains("\"updating\"") && text.contains("this works again in about a minute"),
            "{text}"
        );
    }
    // reading and the calls go on
    let (st, text) = t.call("GET", &format!("/svc/{svc}/health"), None).await;
    assert_eq!((st, text.as_str()), (200, "{\"ok\":true}"));
    assert_eq!(r.service_state(&svc), model, "nothing was changed");
    // the pause has a limit: not accepted in time, the new one is removed, the old one goes on and is not held any more
    let ctl = r.ctl.clone();
    until("the pause ends", 240, || {
        let ctl = ctl.clone();
        async move { ctl.update_report()["last"]["ok"] == false && ctl.update_report()["now"].is_null() }
    })
    .await;
    let (st, _) = r
        .ctl
        .primary()
        .unwrap()
        .call("PUT", "/node/v1/desired", Some(json!({})))
        .await;
    assert_ne!(st, 409);
    assert_eq!(
        r.node_containers().len(),
        1,
        "{:?} {}",
        r.node_containers(),
        r.ctl.update_report()
    );
    assert_eq!(r.service_state(&svc), model);
}

/// The record cannot be written (the disk is full from the handover on): the update is not counted as proven, the old node keeps its
/// restart policy, and whatever crashes after that, one node is the node a minute later.
#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn a_record_that_cannot_be_written_leaves_the_old_node_its_restart_policy() {
    let mut r = Rig::new("full").await;
    let (a, b) = (r.node_image("a").await, r.node_image("b").await);
    node_with(&r, &a, 120, 6);
    r.connected().await;
    let (svc, _) = r.service().await;
    let model = r.service_state(&svc);
    r.ctl.auto.store(false, Ordering::SeqCst);
    let (st, body) = r.update(json!({"image": b})).await;
    assert_eq!(st, 202, "{body}");
    let ctl = r.ctl.clone();
    until("the new node stands by", 60, || {
        let ctl = ctl.clone();
        async move {
            ctl.standby()
                .is_some_and(|s| s.beats.load(Ordering::SeqCst) >= 2)
        }
    })
    .await;
    // a folder where the temporary file goes: every write of the record fails from here on
    let mount = format!("{}:/s", r.state.display());
    docker(&[
        "run",
        "--rm",
        "-v",
        &mount,
        "busybox",
        "mkdir",
        "/s/update.json.tmp",
    ]);
    r.ctl.auto.store(true, Ordering::SeqCst);
    let ctl = r.ctl.clone();
    until("the new node is in charge", 120, || {
        let ctl = ctl.clone();
        async move {
            ctl.primary()
                .is_some_and(|p| p.kind == "charge" && p.last.lock().unwrap().is_some())
        }
    })
    .await;
    // not proven: the old node's policy stays, and a crash of the new node leaves one node
    tokio::time::sleep(Duration::from_secs(15)).await;
    let old = r.node();
    assert_eq!(
        docker(&["inspect", "-f", "{{.HostConfig.RestartPolicy.Name}}", &old]),
        "unless-stopped"
    );
    let new = r
        .running_nodes()
        .into_iter()
        .find(|n| *n != old)
        .expect("a new node runs");
    docker(&["kill", &new]);
    tokio::time::sleep(Duration::from_secs(60)).await;
    let open: Vec<_> = r
        .ctl
        .kinds()
        .into_iter()
        .filter(|k| k.2 && k.1 != "standby")
        .collect();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(r.service_state(&svc), model);
    let (st, text) = r
        .ctl
        .primary()
        .unwrap()
        .call("GET", &format!("/svc/{svc}/health"), None)
        .await;
    assert_eq!((st, text.as_str()), (200, "{\"ok\":true}"));
}

/// The control (or the network) is away for two minutes right after the handover, and the new node is healthy: nobody else takes the
/// charge, the new node keeps it, the update is proven without the control, and when the control is back one node is the node's.
#[tokio::test]
#[ignore = "needs a Docker daemon with registry:2, busybox and gcr.io/distroless/cc-debian13"]
async fn the_control_away_for_two_minutes_after_the_handover_changes_nothing() {
    let mut r = Rig::new("away").await;
    let (a, b) = (r.node_image("a").await, r.node_image("b").await);
    node_with(&r, &a, 120, 6);
    r.connected().await;
    let (svc, _) = r.service().await;
    let model = r.service_state(&svc);
    let (st, body) = r.update(json!({"image": b})).await;
    assert_eq!(st, 202, "{body}");
    let ctl = r.ctl.clone();
    until("the new node is in charge", 120, || {
        let ctl = ctl.clone();
        async move {
            ctl.primary()
                .is_some_and(|p| p.kind == "charge" && p.last.lock().unwrap().is_some())
        }
    })
    .await;
    let new = r
        .running_nodes()
        .into_iter()
        .find(|n| *n != r.node())
        .expect("a new node runs");
    let new_started = docker(&["inspect", "-f", "{{.Id}} {{.State.StartedAt}}", &new]);
    r.ctl.away_for(120).await;
    // the control is back: the new node, which held the charge all along, is the node's, and nothing else is
    let ctl = r.ctl.clone();
    until("a node dials again", 120, || {
        let ctl = ctl.clone();
        async move {
            ctl.primary()
                .is_some_and(|p| p.last.lock().unwrap().is_some())
        }
    })
    .await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let open: Vec<_> = r
        .ctl
        .kinds()
        .into_iter()
        .filter(|k| k.2 && k.1 != "standby")
        .collect();
    assert_eq!(open.len(), 1, "{open:?}");
    // the new node was never restarted, the old one ended after it was proven without the control, and the update is written down
    assert_eq!(
        docker(&["inspect", "-f", "{{.Id}} {{.State.StartedAt}}", &new]),
        new_started
    );
    assert_eq!(
        r.running_nodes(),
        std::slice::from_ref(&new),
        "{:?}",
        r.node_containers()
    );
    let rec = r.record();
    assert_eq!(rec["last"]["ok"], true, "{rec}");
    assert_eq!(r.service_state(&svc), model);
    // the service is the node's to answer for as soon as it has adopted it again
    let mut answer = (0, String::new());
    for _ in 0..60 {
        answer = r
            .ctl
            .primary()
            .unwrap()
            .call("GET", &format!("/svc/{svc}/health"), None)
            .await;
        if answer.0 == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!((answer.0, answer.1.as_str()), (200, "{\"ok\":true}"));
}
