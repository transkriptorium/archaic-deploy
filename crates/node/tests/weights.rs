//! Models come to a node only through the paired tunnel, and a service that needs one starts only when all of it is there.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_agent::AgentPolicy;
use archaic_deploy_catalogue::{Announce, MAX_PART, Missing, Put, Store, Weights};
use archaic_deploy_core::{
    Deployment, DeploymentName, HostName, ModelFile, Mount, PlanItem, Settings, digest_of,
};
use archaic_deploy_fleet::wire::{NodeApply, Phase};
use archaic_deploy_fleet::{Limits, NodeConn};
use archaic_deploy_node::{NodeState, PolicyHost, RunCfg, run};
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use support::fake::{FakeClock, FakeHost, SwitchProbe};
use support::{control, paired_state, temp_dir};

const DAY: u64 = 86_400;
const NOW: u64 = 20_000 * DAY;
const IMAGE: &str = "a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";

struct Rig {
    fake: FakeHost,
    dir: PathBuf,
    models: PathBuf,
    conn: NodeConn,
    _control: support::Control,
    node: tokio::task::JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.node.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn store(models: &std::path::Path) -> Store {
    Store::new(models, 100, None, Box::new(|| Some(10_000))).unwrap()
}

/// A connected node with 10,000 bytes free, 100 of them to stay; `prep` sees its models' folder first.
async fn rig(name: &str, models: bool, prep: impl AsyncFnOnce(&Store)) -> Rig {
    let c = control().await;
    let dir = temp_dir(name);
    let me = paired_state(&dir, &c);
    let root = dir.join("models");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    prep(&store(&root)).await;
    let policy = AgentPolicy::for_node("reg.test", vec![root.clone()], vec![]).unwrap();
    let fake = FakeHost::default();
    let host = Arc::new(PolicyHost::new(fake.clone(), policy, "fleet-a".into()).unwrap());
    let mut cfg = RunCfg::new(NodeState::load(&dir).unwrap());
    cfg.heartbeat = Duration::from_millis(50);
    cfg.tick = Duration::from_millis(20);
    cfg.poll = Duration::from_millis(10);
    cfg.weights = models.then(|| Arc::new(store(&root)));
    let (probe, clock) = (SwitchProbe::up(), FakeClock::new(NOW));
    let node = tokio::spawn(run(cfg, host, Arc::new(probe), Arc::new(clock)));
    let conn = c.node_conn(&me, &Limits::default()).await;
    Rig {
        fake,
        dir,
        models: root,
        conn,
        _control: c,
        node,
    }
}

async fn nothing(_: &Store) {}

impl Rig {
    async fn send(&self, method: &str, path: &str, body: impl Into<Body>) -> (StatusCode, Value) {
        let req = Request::builder().method(method).uri(path);
        let req = req
            .header("content-type", "application/json")
            .body(body.into())
            .unwrap();
        let r = self.conn.send(req).await.unwrap();
        let status = r.status();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&b).unwrap_or_default())
    }
    async fn announce(&self, digest: &str, files: &[ModelFile]) -> (StatusCode, Value) {
        let a = json!(Announce {
            files: files.to_vec()
        });
        self.send("PUT", &format!("/node/v1/weights/{digest}"), a.to_string())
            .await
    }
    async fn part(
        &self,
        digest: &str,
        path: &str,
        offset: u64,
        b: impl Into<Body>,
    ) -> (StatusCode, Value) {
        let at = format!("/node/v1/weights/{digest}/part?path={path}&offset={offset}");
        self.send("PUT", &at, b).await
    }
    async fn apply(&self, deployments: Vec<Deployment>) -> (StatusCode, Value) {
        let to = |d: &Deployment| -> PlanItem {
            serde_json::from_value(
                json!({"name": d.name, "action": "create", "host": "node1", "from": null,
                "to": d.placement, "container": null, "leases": 0, "reason": ""}),
            )
            .unwrap()
        };
        let a = NodeApply {
            proceed_without: Default::default(),
            plan_id: "p1".into(),
            plan_hash: "h".into(),
            actor: "admin".into(),
            phase: Phase::Start,
            items: deployments.iter().map(to).collect(),
            deployments,
            allow_moves: false,
            force_leases: false,
        };
        self.send(
            "PUT",
            "/node/v1/desired",
            serde_json::to_string(&a).unwrap(),
        )
        .await
    }
    fn started(&self) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| c.starts_with("start"))
            .count()
    }
}

fn model(b: &[u8]) -> (String, Vec<ModelFile>) {
    // `printf` of the same bytes through `sha256sum` is what a source would say
    use std::io::Write;
    let mut p = std::process::Command::new("sha256sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    p.stdin.take().unwrap().write_all(b).unwrap();
    let out = p.wait_with_output().unwrap().stdout;
    let sha = String::from_utf8(out[..64].to_vec()).unwrap();
    let files = vec![ModelFile {
        path: "sub dir/model.pt".into(),
        size: b.len() as u64,
        sha256: Some(sha),
    }];
    (digest_of(&files).unwrap(), files)
}

const PATH: &str = "sub%20dir%2Fmodel.pt";

fn dep(name: &str, port: u16, host_path: String) -> Deployment {
    let mut d: Deployment = serde_json::from_value(json!({
        "name": name, "service": "kraken",
        "image": format!("reg.test/archaic/deploy-kraken@sha256:{IMAGE}"),
        "settings": {"gpu_memory_mib": 0},
        "placement": {"host": "node1", "gpu": 0, "port": port, "bind": "127.0.0.1", "cpu_only": true},
        "policy": "always_on",
    }))
    .unwrap();
    let Settings::Service(s) = &mut d.settings else {
        unreachable!()
    };
    s.mounts.push(Mount {
        host_path,
        container_path: "/models/current".into(),
        read_only: true,
        scratch: false,
    });
    assert_eq!(d.name, DeploymentName::try_new(name).unwrap());
    assert_eq!(d.placement.host, HostName::try_new("node1").unwrap());
    d
}

#[tokio::test]
async fn a_model_comes_through_the_tunnel_and_then_its_services_start() {
    let r = rig("weights-whole", true, nothing).await;
    let (d, f) = model(b"0123456789");
    let folder = r.models.join(d.replace(':', "-")).display().to_string();
    let services = || {
        vec![
            dep("one", 8300, folder.clone()),
            dep("two", 8301, folder.clone()),
        ]
    };

    // the model is not there: the whole set is refused, and nothing is pulled or started
    let (s, b) = r.apply(services()).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        b["error"]
            .as_str()
            .unwrap()
            .contains("is not on this machine"),
        "{b}"
    );
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());

    let (s, b) = r.announce(&d, &f).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let missing: Vec<Missing> = serde_json::from_value(b).unwrap();
    assert_eq!(
        missing,
        [Missing {
            path: "sub dir/model.pt".into(),
            have: 0
        }]
    );
    let (s, b) = r.part(&d, PATH, 0, "01234").await;
    assert_eq!(
        (s, serde_json::from_value(b).unwrap()),
        (
            StatusCode::OK,
            Put {
                have: 5,
                whole: false
            }
        )
    );
    // half a model is none
    assert_eq!(
        r.apply(services()).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (s, b) = r.part(&d, PATH, 0, "01234").await;
    assert_eq!(
        (s, &b["code"], &b["have"]),
        (StatusCode::CONFLICT, &json!("go_on_at"), &json!(5))
    );
    let (_, b) = r.part(&d, PATH, 5, "56789").await;
    assert_eq!(
        serde_json::from_value::<Put>(b).unwrap(),
        Put {
            have: 10,
            whole: true
        }
    );

    // two services share the one folder
    assert_eq!(r.apply(services()).await.0, StatusCode::ACCEPTED);
    for _ in 0..500 {
        if r.started() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(r.started(), 2, "{:?}", r.fake.calls());
    let (s, b) = r.send("GET", "/node/v1/weights", "").await;
    let w: Weights = serde_json::from_value(b).unwrap();
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (w.root, w.free, w.keeps),
        (r.models.display().to_string(), Some(10_000), 100)
    );
    assert_eq!(w.held.len(), 1);
    assert_eq!(
        (w.held[0].bytes, w.held[0].whole, w.held[0].used),
        (10, true, NOW)
    );
}

#[tokio::test]
async fn refusals_have_a_code_and_the_figures() {
    let r = rig("weights-refused", true, nothing).await;
    let (d, f) = model(&[b'x'; 9_901]);
    let (s, b) = r.announce(&d, &f).await;
    assert_eq!(
        (s, &b["code"]),
        (StatusCode::INSUFFICIENT_STORAGE, &json!("no_room")),
        "{b}"
    );
    assert!(b["error"].as_str().unwrap().contains("9901"), "{b}");
    let (d, f) = model(b"0123456789");
    let (s, b) = r.part(&d, PATH, 0, "0").await;
    assert_eq!(
        (s, &b["code"]),
        (StatusCode::NOT_FOUND, &json!("not_announced"))
    );
    r.announce(&d, &f).await;
    let (s, b) = r.part(&d, PATH, 0, "012345678X").await;
    assert_eq!(
        (s, &b["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("wrong"))
    );
    let (s, _) = r.part(&d, "..%2F..%2Fx", 0, "0").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = r.announce("sha256:..%2F..", &f).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_part_beyond_its_limit_is_cut_off() {
    let r = rig("weights-limit", true, nothing).await;
    let size = MAX_PART + 10;
    let files = vec![ModelFile {
        path: "m".into(),
        size,
        sha256: Some("a".repeat(64)),
    }];
    let d = digest_of(&files).unwrap();
    // this store believes in a big disk
    drop(r);
    let r = big().await;
    assert_eq!(r.announce(&d, &files).await.0, StatusCode::OK);
    let (s, b) = r
        .part(&d, "m", 0, Bytes::from(vec![0; size as usize]))
        .await;
    assert_eq!(
        (s, &b["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("wrong")),
        "{b}"
    );
    // for its length, and not only for its sum in the end
    assert!(b["error"].as_str().unwrap().contains("more than"), "{b}");
    let (_, b) = r.announce(&d, &files).await;
    assert_eq!(b[0]["have"], 0);
    // one of the full size is fine
    let (s, b) = r
        .part(&d, "m", 0, Bytes::from(vec![0; MAX_PART as usize]))
        .await;
    assert_eq!((s, &b["have"]), (StatusCode::OK, &json!(MAX_PART)));
}

async fn big() -> Rig {
    let c = control().await;
    let dir = temp_dir("weights-big");
    let me = paired_state(&dir, &c);
    let root = dir.join("models");
    std::fs::create_dir_all(&root).unwrap();
    let policy = AgentPolicy::for_node("reg.test", vec![root.clone()], vec![]).unwrap();
    let fake = FakeHost::default();
    let host = Arc::new(PolicyHost::new(fake.clone(), policy, "fleet-a".into()).unwrap());
    let mut cfg = RunCfg::new(NodeState::load(&dir).unwrap());
    let s = Store::new(&root, 0, None, Box::new(|| Some(1 << 40))).unwrap();
    cfg.weights = Some(Arc::new(s));
    let clock = Arc::new(FakeClock::new(NOW));
    let node = tokio::spawn(run(cfg, host, Arc::new(SwitchProbe::up()), clock));
    let conn = c.node_conn(&me, &Limits::default()).await;
    Rig {
        fake,
        dir,
        models: root,
        conn,
        _control: c,
        node,
    }
}

#[tokio::test]
async fn a_node_without_a_folder_for_models_says_so() {
    let r = rig("weights-none", false, nothing).await;
    let (d, f) = model(b"0123456789");
    let (s, b) = r.announce(&d, &f).await;
    assert_eq!(
        (s, &b["code"]),
        (StatusCode::NOT_FOUND, &json!("no_model_root"))
    );
    assert_eq!(
        r.send("GET", "/node/v1/weights", "").await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn only_a_models_own_folder_is_mounted_from_there() {
    let r = rig("weights-path", true, nothing).await;
    std::fs::create_dir(r.models.join("other")).unwrap();
    std::os::unix::fs::symlink(&r.models, r.dir.join("alias")).unwrap();
    let root = r.models.display();
    let alias = r.dir.join("alias").display().to_string();
    for p in [
        format!("{root}"),
        format!("{root}/other"),
        format!("{alias}/other"),
    ] {
        let (s, b) = r.apply(vec![dep("one", 8300, p.clone())]).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{p}: {b}");
        assert!(b["error"].as_str().unwrap().contains("model"), "{p}: {b}");
    }
    assert!(r.fake.calls().is_empty());
}

/// Until its image is pulled a deployment is not yet among the desired ones, and that can take half an hour.
#[tokio::test]
async fn a_model_is_safe_from_the_moment_its_service_was_accepted() {
    let (d, f) = model(&[b'a'; 5_000]);
    let r = rig("weights-safe", true, async |s: &Store| {
        let used = NOW - 5 * DAY;
        s.begin(&d, &f, &Default::default(), used).await.unwrap();
        let body = futures_util::stream::iter([Ok::<_, String>(Bytes::from(vec![b'a'; 5_000]))]);
        s.put(&d, "sub dir/model.pt", 0, body, used).await.unwrap();
    })
    .await;
    r.fake.stall_pull(true);
    let folder = r.models.join(d.replace(':', "-")).display().to_string();
    let (s, b) = r.apply(vec![dep("one", 8300, folder)]).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    // this one would fit only in its place
    let (other, fo) = model(&[b'o'; 9_950]);
    assert_eq!(
        r.announce(&other, &fo).await.0,
        StatusCode::INSUFFICIENT_STORAGE
    );
    assert!(store(&r.models).whole(&d).is_some());
}

#[tokio::test]
async fn a_node_that_starts_removes_what_nobody_wanted_for_long() {
    let (old, fo) = model(b"old");
    let (kept, fk) = model(b"kept");
    let name = "sub dir/model.pt";
    let r = rig("weights-clean", true, async |s: &Store| {
        for (d, f, b, used) in [
            (&old, &fo, "old", NOW - 15 * DAY),
            (&kept, &fk, "kept", NOW - 13 * DAY),
        ] {
            s.begin(d, f, &Default::default(), used).await.unwrap();
            let body = futures_util::stream::iter([Ok::<_, String>(Bytes::from(b))]);
            s.put(d, name, 0, body, used).await.unwrap();
        }
    })
    .await;
    let s = store(&r.models);
    for _ in 0..500 {
        if s.whole(&old).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(s.whole(&old).is_none());
    assert!(s.whole(&kept).is_some());
}
