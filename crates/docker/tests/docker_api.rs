use std::sync::{Arc, Mutex};

use archaic_deploy_core::{
    ContainerId, ContainerRuntime, ContainerSpec, ContainerState, LABEL_DEPLOYMENT, Mount,
};
use archaic_deploy_docker::DockerRuntime;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

type Calls = Arc<Mutex<Vec<(String, String, Value)>>>;

/// A mock Docker Engine: routes on method and path after the `/v1.xx` prefix.
async fn serve() -> (DockerRuntime, Calls) {
    async fn handle(State(calls): State<Calls>, m: Method, uri: Uri, body: Bytes) -> Response {
        // bollard adds a `/v1.xx` prefix on some versions; accept both.
        let full = uri.path();
        let path = match full.strip_prefix("/v") {
            Some(rest) => rest.find('/').map_or("", |n| &rest[n..]).to_string(),
            None => full.to_string(),
        };
        let json_body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        calls.lock().unwrap().push((
            m.to_string(),
            format!("{path}?{}", uri.query().unwrap_or("")),
            json_body,
        ));
        match (m.as_str(), path.as_str()) {
            ("POST", "/containers/create") => (
                StatusCode::CREATED,
                axum::Json(json!({"Id": "abc", "Warnings": []})),
            )
                .into_response(),
            ("POST", "/containers/abc/start") => StatusCode::NO_CONTENT.into_response(),
            ("POST", "/containers/abc/stop") => StatusCode::NO_CONTENT.into_response(),
            ("DELETE", "/containers/abc") => StatusCode::NO_CONTENT.into_response(),
            ("GET", "/containers/run/json") => {
                axum::Json(json!({"Id": "run", "State": {"Running": true, "ExitCode": 0}}))
                    .into_response()
            }
            ("GET", "/containers/dead/json") => {
                axum::Json(json!({"Id": "dead", "State": {"Running": false, "ExitCode": 137}}))
                    .into_response()
            }
            ("GET", "/containers/json") => axum::Json(json!([
                {"Id": "run", "Labels": {"archaic-deploy.deployment": "qwen"}},
                {"Id": "dead", "Labels": {"archaic-deploy.deployment": "pero"}}
            ]))
            .into_response(),
            ("GET", "/containers/abc/logs") => {
                let mut b = Vec::new();
                for (kind, line) in [(1u8, "one\n"), (2u8, "two\n")] {
                    b.extend([kind, 0, 0, 0]);
                    b.extend((line.len() as u32).to_be_bytes());
                    b.extend(line.as_bytes());
                }
                b.into_response()
            }
            _ => (
                StatusCode::NOT_FOUND,
                axum::Json(json!({"message": "no such container"})),
            )
                .into_response(),
        }
    }
    let calls = Calls::default();
    let app = Router::new().fallback(handle).with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        DockerRuntime::connect_http(&format!("http://{addr}")).unwrap(),
        calls,
    )
}

fn spec() -> ContainerSpec {
    ContainerSpec {
        name: "archaic-deploy-qwen".into(),
        image: "vllm/vllm-openai:v0".into(),
        args: vec!["--model".into(), "m".into()],
        env: [("K".to_string(), "V".to_string())].into(),
        labels: [(LABEL_DEPLOYMENT.to_string(), "qwen".to_string())].into(),
        publish: Some(("127.0.0.1".parse().unwrap(), 8300, 8000)),
        gpu: 0,
        mounts: vec![
            Mount {
                host_path: "/m".into(),
                container_path: "/models".into(),
                read_only: true,
            },
            Mount {
                host_path: "/w".into(),
                container_path: "/work".into(),
                read_only: false,
            },
        ],
    }
}

#[tokio::test]
async fn start_creates_with_labels_gpu_and_port_binding() {
    let (rt, calls) = serve().await;
    let id = rt.start(&spec()).await.unwrap();
    assert_eq!(id, ContainerId("abc".into()));
    let calls = calls.lock().unwrap();
    let create = calls
        .iter()
        .find(|c| c.1.starts_with("/containers/create"))
        .unwrap();
    assert!(create.1.contains("name=archaic-deploy-qwen"));
    let b = &create.2;
    assert_eq!(b["Labels"][LABEL_DEPLOYMENT], "qwen");
    assert_eq!(b["Cmd"], json!(["--model", "m"]));
    assert_eq!(b["Env"], json!(["K=V"]));
    let hc = &b["HostConfig"];
    assert_eq!(hc["PortBindings"]["8000/tcp"][0]["HostIp"], "127.0.0.1");
    assert_eq!(hc["PortBindings"]["8000/tcp"][0]["HostPort"], "8300");
    assert_eq!(hc["DeviceRequests"][0]["DeviceIDs"], json!(["0"]));
    assert_eq!(hc["DeviceRequests"][0]["Capabilities"], json!([["gpu"]]));
    assert_eq!(hc["Binds"], json!(["/m:/models:ro", "/w:/work:rw"]));
    assert_eq!(hc["RestartPolicy"]["Name"], "no");
    assert!(hc.get("ShmSize").is_none());
    assert!(
        calls
            .iter()
            .any(|c| c.0 == "POST" && c.1.starts_with("/containers/abc/start"))
    );
    // a stale container of the same name is removed first
    assert_eq!(calls[0].0, "DELETE");
}

#[tokio::test]
async fn gpu_is_pinned_to_the_specified_index() {
    let (rt, calls) = serve().await;
    rt.start(&ContainerSpec { gpu: 3, ..spec() }).await.unwrap();
    let calls = calls.lock().unwrap();
    let create = calls
        .iter()
        .find(|c| c.1.starts_with("/containers/create"))
        .unwrap();
    assert_eq!(
        create.2["HostConfig"]["DeviceRequests"][0]["DeviceIDs"],
        json!(["3"])
    );
}

#[tokio::test]
async fn state_maps_running_exited_and_404() {
    let (rt, _) = serve().await;
    assert_eq!(
        rt.state(&ContainerId("run".into())).await.unwrap(),
        ContainerState::Running
    );
    assert_eq!(
        rt.state(&ContainerId("dead".into())).await.unwrap(),
        ContainerState::Exited { code: 137 }
    );
    assert_eq!(
        rt.state(&ContainerId("gone".into())).await.unwrap(),
        ContainerState::Missing
    );
}

#[tokio::test]
async fn list_managed_reads_the_label() {
    let (rt, calls) = serve().await;
    let list = rt.list_managed().await.unwrap();
    let got: Vec<_> = list
        .iter()
        .map(|m| (m.deployment.to_string(), m.state))
        .collect();
    assert_eq!(
        got,
        [
            ("qwen".to_string(), ContainerState::Running),
            ("pero".to_string(), ContainerState::Exited { code: 137 })
        ]
    );
    let q = calls.lock().unwrap()[0].1.clone();
    assert!(
        q.contains("label") && q.contains("archaic-deploy.deployment"),
        "{q}"
    );
}

#[tokio::test]
async fn logs_returns_the_tail() {
    let (rt, calls) = serve().await;
    assert_eq!(
        rt.logs(&ContainerId("abc".into()), 50).await.unwrap(),
        ["one", "two"]
    );
    assert!(calls.lock().unwrap()[0].1.contains("tail=50"));
}

#[tokio::test]
async fn stop_stops_then_removes() {
    let (rt, calls) = serve().await;
    rt.stop(&ContainerId("abc".into())).await.unwrap();
    let calls = calls.lock().unwrap();
    assert!(calls[0].1.starts_with("/containers/abc/stop") && calls[0].1.contains("t=30"));
    assert_eq!(calls[1].0, "DELETE");
}
