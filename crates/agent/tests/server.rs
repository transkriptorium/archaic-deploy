mod support;

use std::sync::Arc;

use archaic_deploy_agent::nvml::{NvmlApi, NvmlGpus};
use archaic_deploy_agent::{AgentPolicy, read_key_file, router, serve};
use archaic_deploy_core::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use support::FakeHost;
use tower::ServiceExt;

/// A temp root holding `m1` and a symlink `link` that points outside it.
fn root() -> std::path::PathBuf {
    let r = std::env::temp_dir().join(format!("agent-policy-{}", std::process::id()));
    std::fs::create_dir_all(r.join("m1")).unwrap();
    let _ = std::os::unix::fs::symlink("/etc", r.join("link"));
    r
}

fn policy() -> AgentPolicy {
    AgentPolicy::new(vec!["registry.example/".into()], vec![root()]).unwrap()
}

fn app() -> (Router, Arc<FakeHost>) {
    let host = Arc::new(FakeHost::new());
    (router(host.clone(), "k".into(), policy()), host)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(k) = key {
        req = req.header("authorization", format!("Bearer {k}"));
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn spec() -> Value {
    json!({"name": "archaic-deploy-dep", "image": "registry.example/vllm:1", "args": [], "env": {}, "labels": {LABEL_DEPLOYMENT: "dep"},
           "publish": null, "gpu": 0, "mounts": []})
}

#[tokio::test]
async fn healthz_needs_no_key() {
    let (app, _) = app();
    assert_eq!(
        call(&app, "GET", "/healthz", None, None).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn missing_key_is_401_and_nothing_started() {
    let (app, host) = app();
    let (s, body) = call(&app, "POST", "/v1/containers", None, Some(spec())).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(body["error"].is_string());
    assert!(host.calls().is_empty());
}

#[tokio::test]
async fn wrong_key_is_401() {
    let (app, host) = app();
    for key in ["x", "kk", ""] {
        assert_eq!(
            call(&app, "GET", "/v1/gpus", Some(key), None).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        call(
            &app,
            "POST",
            "/v1/containers/c-dep/stop",
            Some("nope"),
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert!(host.calls().is_empty());
}

#[tokio::test]
async fn gpus_lists_what_the_source_reports() {
    let (app, host) = app();
    host.set_gpus(vec![GpuInfo {
        index: 0,
        total_mib: 24000,
        free_mib: 20000,
        holders: vec![],
    }]);
    let (s, body) = call(&app, "GET", "/v1/gpus", Some("k"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body[0]["total_mib"], 24000);
}

#[tokio::test]
async fn start_then_state_then_stop_round_trips() {
    let (app, host) = app();
    let (s, body) = call(&app, "POST", "/v1/containers", Some("k"), Some(spec())).await;
    assert_eq!((s, body["id"].as_str()), (StatusCode::OK, Some("c-dep")));
    let (_, body) = call(&app, "GET", "/v1/containers/c-dep", Some("k"), None).await;
    assert_eq!(body["state"], "Running");
    let (_, list) = call(&app, "GET", "/v1/containers", Some("k"), None).await;
    assert_eq!(list[0]["deployment"], "dep");
    assert_eq!(
        call(&app, "POST", "/v1/containers/c-dep/stop", Some("k"), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, "GET", "/v1/containers/c-dep", Some("k"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(host.calls(), ["start archaic-deploy-dep", "stop c-dep"]);
}

#[tokio::test]
async fn logs_tail_query() {
    let (app, host) = app();
    host.add_container("c-dep", "dep", ContainerState::Running);
    host.set_logs(&["a", "b", "c"]);
    let (_, body) = call(
        &app,
        "GET",
        "/v1/containers/c-dep/logs?tail=2",
        Some("k"),
        None,
    )
    .await;
    assert_eq!(body["lines"], json!(["b", "c"]));
    let (s, body) = call(
        &app,
        "GET",
        "/v1/containers/c-dep/logs?tail=abc",
        Some("k"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(body["error"].is_string());
}

#[tokio::test]
async fn wrong_key_on_list_and_logs() {
    let (app, host) = app();
    host.add_container("c-dep", "dep", ContainerState::Running);
    for uri in [
        "/v1/containers",
        "/v1/containers/c-dep",
        "/v1/containers/c-dep/logs",
    ] {
        assert_eq!(
            call(&app, "GET", uri, Some("bad"), None).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert!(host.calls().is_empty());
}

#[tokio::test]
async fn foreign_container_is_404_and_never_stopped() {
    let (app, host) = app();
    host.add_container("c-dep", "dep", ContainerState::Running);
    for (m, uri) in [
        ("POST", "/v1/containers/other/stop"),
        ("GET", "/v1/containers/other"),
        ("GET", "/v1/containers/other/logs"),
    ] {
        assert_eq!(
            call(&app, m, uri, Some("k"), None).await.0,
            StatusCode::NOT_FOUND
        );
    }
    assert!(host.calls().is_empty());
}

async fn start_with(edit: impl FnOnce(&mut Value)) -> (StatusCode, Vec<String>) {
    let (app, host) = app();
    let mut s = spec();
    edit(&mut s);
    let (st, _) = call(&app, "POST", "/v1/containers", Some("k"), Some(s)).await;
    (st, host.calls())
}

#[tokio::test]
async fn policy_refuses_dangerous_specs_before_the_host() {
    let mount = |p: &str| json!([{"host_path": p, "container_path": "/m", "read_only": false}]);
    let cpath = |c: &str| json!({"mounts": [{"host_path": root().join("m1").to_str().unwrap(), "container_path": c, "read_only": true}]});
    let cases = [
        ("image", json!({"image": "evil/x"})),
        // an agent has no network without a way out, so it starts nothing that needs walls
        ("closed", json!({"closed": "function"})),
        (
            "glue without walls",
            json!({"image": "registry.example/archaic/glue-crop:1"}),
        ),
        ("socket", json!({"mounts": mount("/var/run/docker.sock")})),
        (
            "socket under root",
            json!({"mounts": mount(root().join("docker.sock").to_str().unwrap())}),
        ),
        ("root", json!({"mounts": mount("/")})),
        ("outside", json!({"mounts": mount("/etc")})),
        (
            "dotdot",
            json!({"mounts": mount(&format!("{}/../../etc", root().display()))}),
        ),
        (
            "symlink out",
            json!({"mounts": mount(root().join("link").to_str().unwrap())}),
        ),
        (
            "missing",
            json!({"mounts": mount(root().join("nope").to_str().unwrap())}),
        ),
        ("relative", json!({"mounts": mount("srv/models")})),
        (
            "public publish",
            json!({"publish": ["0.0.0.0", 8300, 8000]}),
        ),
        ("no label", json!({"labels": {}})),
        ("low port", json!({"publish": ["10.0.0.5", 80, 8000]})),
        ("foreign name", json!({"name": "other"})),
        ("bad name", json!({"name": "archaic-deploy-Bad_Name"})),
        ("rel cpath", cpath("m")),
        ("colon cpath", cpath("/m:/etc")),
        ("comma cpath", cpath("/m,bind")),
        ("dotdot cpath", cpath("/m/../etc")),
    ];
    for (name, patch) in cases {
        let (st, calls) = start_with(|s| {
            s.as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone())
        })
        .await;
        assert_eq!((name, st), (name, StatusCode::FORBIDDEN));
        assert!(calls.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn policy_allows_a_good_spec() {
    let (st, calls) = start_with(|s| {
        s["publish"] = json!(["10.0.0.5", 8300, 8000]);
        s["mounts"] =
            json!([{"host_path": root().join("m1").to_str().unwrap(), "container_path": "/m", "read_only": true}]);
    })
    .await;
    assert_eq!(
        (st, calls),
        (StatusCode::OK, vec!["start archaic-deploy-dep".to_string()])
    );
}

#[tokio::test]
async fn oversized_body_is_refused() {
    let (app, host) = app();
    let mut s = spec();
    s["args"] = json!(["x".repeat(2 << 20)]);
    let (st, _) = call(&app, "POST", "/v1/containers", Some("k"), Some(s)).await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(host.calls().is_empty());
}

#[test]
fn policy_needs_a_prefix_and_sane_roots() {
    assert!(AgentPolicy::new(vec![], vec![]).is_err());
    assert!(AgentPolicy::new(vec!["a/".into()], vec!["/".into()]).is_err());
    assert!(AgentPolicy::new(vec!["a/".into()], vec!["rel".into()]).is_err());
    assert!(AgentPolicy::new(vec!["a/".into()], vec!["/nonexistent-root".into()]).is_err());
}

#[tokio::test]
async fn bad_container_id_is_400_and_host_untouched() {
    let (app, host) = app();
    let (s, _) = call(
        &app,
        "POST",
        "/v1/containers/bad%20id/stop",
        Some("k"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(host.calls().is_empty());
}

#[tokio::test]
async fn host_down_is_a_clear_error() {
    let (app, host) = app();
    host.set_down(true);
    let (s, body) = call(&app, "GET", "/v1/gpus", Some("k"), None).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert!(body["error"].as_str().unwrap().contains("unreachable"));
}

#[tokio::test]
async fn empty_key_is_refused_by_serve() {
    let bind = BindAddr::new("127.0.0.1".parse().unwrap()).unwrap();
    let e = serve(
        Arc::new(FakeHost::new()),
        String::new(),
        policy(),
        bind,
        Port::try_new(7070).unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn public_and_unspecified_binds_are_refused() {
    assert!(BindAddr::new("8.8.8.8".parse().unwrap()).is_err());
    assert!(BindAddr::new("0.0.0.0".parse().unwrap()).is_err());
}

struct Stub(Result<Vec<GpuInfo>, HostError>);
impl NvmlApi for Stub {
    fn devices(&self) -> Result<Vec<GpuInfo>, HostError> {
        self.0.clone()
    }
}

#[tokio::test]
async fn nvml_source_maps_devices_and_errors() {
    let gpu = GpuInfo {
        index: 1,
        total_mib: 8,
        free_mib: 4,
        holders: vec![],
    };
    assert_eq!(
        NvmlGpus(Stub(Ok(vec![gpu.clone()]))).gpus().await,
        Ok(vec![gpu])
    );
    let err = HostError::Other("NVML cannot load".into());
    assert_eq!(NvmlGpus(Stub(Err(err.clone()))).gpus().await, Err(err));
}

#[test]
fn key_file_must_be_private() {
    use std::os::unix::fs::PermissionsExt;
    let p = std::env::temp_dir().join(format!("agent-key-{}", std::process::id()));
    std::fs::write(&p, "secret\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(
        read_key_file(&p)
            .unwrap_err()
            .contains("readable by group or others")
    );
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(read_key_file(&p).unwrap(), "secret");
    std::fs::remove_file(&p).unwrap();
}

#[tokio::test]
async fn host_receives_the_canonical_mount_path() {
    let (app, host) = app();
    // A symlink inside the root that stays inside it: allowed, but docker gets the real path.
    let link = root().join("inner");
    let _ = std::os::unix::fs::symlink(root().join("m1"), &link);
    let mut s = spec();
    s["mounts"] =
        json!([{"host_path": link.to_str().unwrap(), "container_path": "/m", "read_only": true}]);
    let (st, _) = call(&app, "POST", "/v1/containers", Some("k"), Some(s)).await;
    assert_eq!(st, StatusCode::OK);
    let real = root().join("m1").canonicalize().unwrap();
    assert_eq!(
        host.started()[0].mounts[0].host_path,
        real.to_str().unwrap()
    );
}

#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    let (app, _) = app();
    let req = Request::get("/v1/containers")
        .header("authorization", "bEaReR k")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn agent_list_returns_labels_and_image() {
    let (app, _) = app();
    call(&app, "POST", "/v1/containers", Some("k"), Some(spec())).await;
    let (_, list) = call(&app, "GET", "/v1/containers", Some("k"), None).await;
    assert_eq!(list[0]["labels"]["archaic-deploy.deployment"], "dep");
    assert!(list[0]["image"].is_string());
}

#[test]
fn old_agent_reply_without_labels_still_parses() {
    let m: archaic_deploy_core::ManagedContainer = serde_json::from_value(
        serde_json::json!({"id": "c", "deployment": "dep", "state": "Running"}),
    )
    .unwrap();
    assert!(m.labels.is_empty() && m.image.is_empty());
}

const DIGEST: &str = "a143c7e345f36a60c9eb5ac12a1cb1813f86b4039849706a19b14c74d44b9c60";

fn node_policy() -> AgentPolicy {
    AgentPolicy::for_node("reg.test", vec![root()], vec![]).unwrap()
}

#[test]
fn image_without_digest_is_refused() {
    let p = node_policy();
    assert!(p.check_image("reg.test/archaic/x:1").is_err());
    assert!(
        p.check_image(&format!("reg.test/archaic/x@sha256:{DIGEST}"))
            .is_ok()
    );
    // Upper-case hex, a short digest and another algorithm are not the anchored form.
    let upper = DIGEST.to_uppercase();
    assert!(
        p.check_image(&format!("reg.test/archaic/x@sha256:{upper}"))
            .is_err()
    );
    assert!(
        p.check_image(&format!("reg.test/archaic/x@sha256:{}", &DIGEST[1..]))
            .is_err()
    );
    assert!(
        p.check_image(&format!("reg.test/archaic/x@sha512:{DIGEST}"))
            .is_err()
    );
}

#[test]
fn digest_with_trailing_junk_is_refused() {
    let p = node_policy();
    for image in [
        format!("reg.test/archaic/x@sha256:{DIGEST}x"),
        format!("reg.test/archaic/x@sha256:{DIGEST}:1"),
        format!("reg.test/archaic/x@sha256:{DIGEST}@sha256:{DIGEST}"),
        format!("reg.test/archaic/x@sha256:{DIGEST} "),
        // The digest of another image, then a tag of this one.
        format!("reg.test/archaic/x@sha256:{DIGEST}/../y:1"),
    ] {
        assert!(p.check_image(&image).is_err(), "{image}");
    }
}

#[test]
fn look_alike_registry_host_is_refused() {
    let p = node_policy();
    for image in [
        format!("reg.test.evil.example/archaic/x@sha256:{DIGEST}"),
        format!("reg.test:5000/archaic/x@sha256:{DIGEST}"),
        format!("reg.testx/archaic/x@sha256:{DIGEST}"),
        format!("evil.example/reg.test/archaic/x@sha256:{DIGEST}"),
    ] {
        assert!(p.check_image(&image).is_err(), "{image}");
    }
    // Userinfo puts the real host after the `@`.
    let userinfo = format!("user@reg.test/archaic/x@sha256:{DIGEST}");
    assert!(p.check_image(&userinfo).is_err());
    // A host without `.` or `:` (other than localhost) would mean Docker Hub.
    for bad in [
        "",
        "reg",
        "reg.test/archaic",
        "reg.test@x",
        "reg test",
        "reg.test:",
        "reg:x",
        "user@reg.test",
        "[::1]:5000",
    ] {
        assert!(
            AgentPolicy::for_node(bad, vec![], vec![]).is_err(),
            "{bad:?}"
        );
    }
    for good in [
        "localhost",
        "localhost:5000",
        "reg.test",
        "reg:5000",
        "10.0.0.5:5000",
    ] {
        assert!(
            AgentPolicy::for_node(good, vec![], vec![]).is_ok(),
            "{good:?}"
        );
    }
}

#[test]
fn agent_prefix_needs_a_slash_after_the_host() {
    for bad in ["reg.test", "/archaic/deploy-", "reg.test.evil.example"] {
        assert!(AgentPolicy::new(vec![bad.into()], vec![]).is_err(), "{bad}");
    }
}

#[test]
fn agent_deploy_prefix_keeps_working() {
    let p = AgentPolicy::new(vec!["reg.test/archaic/deploy-".into()], vec![]).unwrap();
    assert!(
        p.check_image(&format!("reg.test/archaic/deploy-pero@sha256:{DIGEST}"))
            .is_ok()
    );
    // The agent keeps accepting tags; only the node insists on a digest.
    assert!(p.check_image("reg.test/archaic/deploy-pero:1").is_ok());
    assert!(
        p.check_image(&format!(
            "reg.test.evil.example/archaic/deploy-pero@sha256:{DIGEST}"
        ))
        .is_err()
    );
}

#[test]
fn docs_example_agent_flag_is_valid() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let mut seen = 0;
    for doc in ["docs/gpu-checklist.md", "images/README.md"] {
        let text = std::fs::read_to_string(format!("{root}/{doc}")).unwrap();
        for (i, _) in text.match_indices("--allow-image-prefix ") {
            let value = text[i..].split_whitespace().nth(1).unwrap();
            let value = value.trim_matches(['`', '\\']);
            assert!(
                AgentPolicy::new(vec![value.into()], vec![]).is_ok(),
                "{doc}: {value}"
            );
            seen += 1;
        }
    }
    assert!(seen >= 2, "the docs show the flag with a value");
}

#[test]
fn non_loopback_publish_is_refused_on_a_node() {
    let p = node_policy();
    let mut spec: ContainerSpec = serde_json::from_value(spec()).unwrap();
    spec.image = format!("reg.test/archaic/x@sha256:{DIGEST}");
    for ip in [
        "10.0.0.5",
        "172.17.0.1",
        "0.0.0.0",
        "192.168.1.2",
        "::",
        "fd00::1",
        "::ffff:127.0.0.1",
        "127.0.0.2",
        "::1",
    ] {
        spec.publish = Some((ip.parse().unwrap(), 8300, 8000));
        assert!(p.check(&spec).is_err(), "{ip}");
    }
    spec.publish = Some(("127.0.0.1".parse().unwrap(), 8300, 8000));
    assert!(p.check(&spec).is_ok());
    // The agent's own rule still allows a private address.
    spec.image = "registry.example/vllm:1".into();
    spec.publish = Some(("10.0.0.5".parse().unwrap(), 8300, 8000));
    assert!(policy().check(&spec).is_ok());
}

#[test]
fn node_roots_must_not_overlap() {
    let r = root();
    let (a, b) = (r.join("ra"), r.join("rb"));
    std::fs::create_dir_all(a.join("inner")).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    assert!(AgentPolicy::for_node("reg.test", vec![a.clone()], vec![b.clone()]).is_ok());
    // A writable root inside a read-only one, or the other way round, or twice.
    assert!(AgentPolicy::for_node("reg.test", vec![a.clone()], vec![a.join("inner")]).is_err());
    assert!(AgentPolicy::for_node("reg.test", vec![a.join("inner")], vec![a.clone()]).is_err());
    assert!(AgentPolicy::for_node("reg.test", vec![], vec![a.clone(), a.join("inner")]).is_err());
}

#[test]
fn node_roots_keep_off_kernel_and_docker_trees() {
    for tree in ["/run", "/proc", "/sys", "/dev", "/var"] {
        let err = AgentPolicy::for_node("reg.test", vec![tree.into()], vec![]).unwrap_err();
        assert!(err.contains("overlaps"), "{tree}: {err}");
        let err = AgentPolicy::for_node("reg.test", vec![], vec![tree.into()]).unwrap_err();
        assert!(err.contains("overlaps"), "{tree}: {err}");
    }
    // Docker's real data root, wherever the daemon keeps it.
    let r = root();
    let p = node_policy();
    assert!(
        p.clone().keep_off(&r.join("docker")).is_err(),
        "below a root"
    );
    assert!(
        p.clone().keep_off(r.parent().unwrap()).is_err(),
        "above a root"
    );
    assert!(p.keep_off(std::path::Path::new("/var/lib/docker")).is_ok());
}
