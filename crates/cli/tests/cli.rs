use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use archaic_deploy_core::DeploymentName;
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde_json::{Value, json};

const KEY: &str = "operator-secret-key";
const EXAMPLE: &str = "../../examples/deployments.yaml";

fn row(name: &str, state: &str, why: Option<&str>) -> Value {
    json!({"name": name, "service": "vllm", "state": state, "url": "http://10.0.0.5:8300/",
        "started_at": null, "last_failure": why, "gpu_memory_mib": 13000, "last_used": null,
        "restarts": 0, "host": "gpu1"})
}

#[derive(Clone)]
struct Mock {
    rows: Arc<Mutex<Vec<Value>>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    fn set(&self, name: &str, state: &str, why: Option<&str>) -> Value {
        let mut rows = self.rows.lock().unwrap();
        let r = rows.iter_mut().find(|r| r["name"] == name).unwrap();
        *r = row(name, state, why);
        r.clone()
    }
}

/// Serves the operator API. `layout` fails when started; everything else becomes ready.
async fn serve() -> (String, Mock) {
    let m = Mock {
        rows: Arc::new(Mutex::new(vec![
            row("qwen-vl", "stopped", None),
            row("layout", "failed", Some("out of memory")),
            row("slow", "starting", None),
            row("idle", "stopped", None),
        ])),
        log: Arc::default(),
    };
    let app = Router::new()
        .route(
            "/v1/deployments",
            get(|State(m): State<Mock>| async move {
                // A starting deployment is ready by the next poll; `slow` never is.
                let mut rows = m.rows.lock().unwrap();
                let seen = rows.clone();
                for r in rows
                    .iter_mut()
                    .filter(|r| r["state"] == "starting" && r["name"] != "slow")
                {
                    r["state"] = json!("ready");
                }
                Json(seen)
            }),
        )
        .route(
            "/v1/deployments/{n}",
            get(|State(m): State<Mock>, Path(n): Path<String>| async move {
                Json(
                    m.rows
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|r| r["name"] == n.as_str())
                        .cloned(),
                )
            }),
        )
        .route(
            "/v1/deployments/{n}/start",
            post(|State(m): State<Mock>, Path(n): Path<String>| async move {
                m.log.lock().unwrap().push(format!("start {n}"));
                Json(if n == "idle" {
                    m.set(&n, "stopped", None)
                } else if n == "layout" {
                    m.set(&n, "failed", Some("out of memory"))
                } else {
                    m.set(&n, "starting", None)
                })
            }),
        )
        .route(
            "/v1/deployments/{n}/stop",
            post(|State(m): State<Mock>, Path(n): Path<String>| async move {
                m.log.lock().unwrap().push(format!("stop {n}"));
                Json(m.set(&n, "stopped", None))
            }),
        )
        .route(
            "/v1/needs/resolve",
            post(|State(m): State<Mock>, Json(b): Json<Value>| async move {
                m.log.lock().unwrap().push(format!("need {b}"));
                Json(json!({"name": "qwen-vl", "url": "http://10.0.0.5:8300/"}))
            }),
        )
        .with_state(m.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (url, m)
}

fn key_file() -> &'static str {
    // Written once: parallel tests must not truncate each other's copy.
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let p = std::env::temp_dir().join(format!("archaic-deploy-cli-key-{}", std::process::id()));
        std::fs::write(&p, format!("{KEY}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        p.display().to_string()
    })
}

async fn cli(url: &str, args: &[&str]) -> (i32, String) {
    let (code, out, err) = cli3(url, args).await;
    (code, out + &err)
}

/// Exit code, stdout, stderr.
async fn cli3(url: &str, args: &[&str]) -> (i32, String, String) {
    let mut a: Vec<String> = [
        "archaic-deploy",
        "--server",
        url,
        "--key-file",
        key_file(),
        "--poll-ms",
        "10",
    ]
    .map(String::from)
    .into();
    a.extend(args.iter().map(|s| s.to_string()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = archaic_deploy_cli::run(a, &mut out, &mut err).await;
    let (out, err) = (
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    );
    assert!(!out.contains(KEY) && !err.contains(KEY));
    (code, out, err)
}

async fn local(args: &[&str]) -> (i32, String) {
    let a: Vec<String> = ["archaic-deploy"]
        .into_iter()
        .chain(args.iter().copied())
        .map(String::from)
        .collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = archaic_deploy_cli::run(a, &mut out, &mut err).await;
    (
        code,
        String::from_utf8(out).unwrap() + &String::from_utf8(err).unwrap(),
    )
}

#[tokio::test]
async fn check_prints_ok_for_the_example() {
    let (code, out) = local(&["--file", EXAMPLE, "check"]).await;
    assert_eq!((code, out.as_str()), (0, "ok: 5 deployments, 2 hosts\n"));
}

#[tokio::test]
async fn check_fails_on_a_public_bind_with_the_deployment_name() {
    let yaml = std::fs::read_to_string(EXAMPLE).unwrap().replace(
        "bind: 10.0.0.5}\n    policy: always_on\n\n  - name: pero-8401",
        "bind: 8.8.8.8}\n    policy: always_on\n\n  - name: pero-8401",
    );
    let p = std::env::temp_dir().join(format!(
        "archaic-deploy-cli-bad-{}.yaml",
        std::process::id()
    ));
    std::fs::write(&p, yaml).unwrap();
    let (code, out) = local(&["--file", p.to_str().unwrap(), "check"]).await;
    assert_eq!(code, 1);
    assert!(out.contains("layout") && out.contains("8.8.8.8"), "{out}");
}

#[tokio::test]
async fn usage_errors_exit_2() {
    assert_eq!(local(&["nonsense"]).await.0, 2);
}

#[tokio::test]
async fn ls_remote_prints_a_row_per_deployment() {
    let (url, _) = serve().await;
    let (code, out) = cli(&url, &["ls"]).await;
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 5, "{out}");
    assert!(out.contains("qwen-vl") && out.contains("out of memory"));
}

#[tokio::test]
async fn url_remote_exits_1_with_the_reason_when_not_ready() {
    let (url, _) = serve().await;
    let (code, out) = cli(&url, &["url", "layout"]).await;
    assert_eq!(code, 1);
    assert!(
        out.contains("failed") && out.contains("out of memory"),
        "{out}"
    );
}

#[tokio::test]
async fn stop_remote_posts_stop() {
    let (url, m) = serve().await;
    assert_eq!(cli(&url, &["stop", "qwen-vl"]).await.0, 0);
    assert_eq!(*m.log.lock().unwrap(), ["stop qwen-vl"]);
}

#[tokio::test]
async fn a_malformed_name_is_refused_before_any_request() {
    let (url, m) = serve().await;
    let (code, out) = cli(&url, &["stop", "Bad/Name"]).await;
    assert_eq!(code, 1);
    assert!(out.contains("deployment name"), "{out}");
    assert!(m.log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn need_remote_prints_the_url() {
    let (url, m) = serve().await;
    let (code, out) = cli(
        &url,
        &["need", "--service", "vllm", "--min-context", "8000"],
    )
    .await;
    assert_eq!((code, out.as_str()), (0, "http://10.0.0.5:8300/\n"));
    assert!(m.log.lock().unwrap()[0].contains("\"min_context\":8000"));
}

#[tokio::test]
async fn up_exits_nonzero_if_a_deployment_fails() {
    let (url, m) = serve().await;
    let (code, out) = cli(&url, &["--file", EXAMPLE, "up", "qwen-vl"]).await;
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("qwen-vl: ready"));
    let (code, out) = cli(&url, &["--file", EXAMPLE, "up", "qwen-vl", "layout"]).await;
    assert_eq!(code, 1);
    assert!(out.contains("layout: failed: out of memory"), "{out}");
    assert!(m.log.lock().unwrap().contains(&"start layout".to_string()));
}

#[tokio::test]
async fn an_error_writes_nothing_to_stdout() {
    let (url, _) = serve().await;
    let (code, out, err) = cli3(&url, &["url", "layout"]).await;
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.starts_with("error: ") && err.contains("out of memory"));
}

/// The example file with its `layout` deployment renamed, so it can name a mock-only row.
fn file_naming(name: &str) -> String {
    let yaml = std::fs::read_to_string(EXAMPLE)
        .unwrap()
        .replace("name: layout", &format!("name: {name}"));
    let p = std::env::temp_dir().join(format!(
        "archaic-deploy-cli-{name}-{}.yaml",
        std::process::id()
    ));
    std::fs::write(&p, yaml).unwrap();
    p.display().to_string()
}

#[tokio::test]
async fn up_gives_up_and_names_the_stuck_deployment() {
    let (url, _) = serve().await;
    let (code, out) = cli(
        &url,
        &[
            "--file",
            &file_naming("slow"),
            "up",
            "--wait-secs",
            "1",
            "slow",
        ],
    )
    .await;
    assert_eq!(code, 1);
    assert!(
        out.contains("gave up after 1s") && out.contains("slow (starting)"),
        "{out}"
    );
}

#[tokio::test]
async fn up_ends_with_an_error_when_a_target_stays_stopped() {
    let (url, _) = serve().await;
    let (code, out) = cli(&url, &["--file", &file_naming("idle"), "up", "idle"]).await;
    assert_eq!(code, 1);
    assert!(out.contains("idle is stopped"), "{out}");
}

#[tokio::test]
async fn read_leases_from_mock_server() {
    let (url, m) = serve().await;
    m.rows.lock().unwrap()[0]["leases"] = json!(2);
    let r = archaic_deploy_cli::Remote::new(&url, KEY);
    let l = archaic_deploy_cli::live::read_leases(&r).await.unwrap();
    assert_eq!(l[&DeploymentName::try_new("qwen-vl").unwrap()], 2);
    assert_eq!(l[&DeploymentName::try_new("idle").unwrap()], 0);
}
