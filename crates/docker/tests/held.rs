//! Docker holds a container while it starts or removes it, and whoever inspects that one waits: seconds as a rule, half a minute when
//! the disk is slow. Nobody who asks for the others may wait with it.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use archaic_deploy_core::{CONTAINER_PORT, ContainerRuntime, ContainerState, LABEL_DEPLOYMENT};
use archaic_deploy_docker::DockerRuntime;
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::get};
use serde_json::json;

/// How often it was asked about `walled`.
static ASKED: AtomicU32 = AtomicU32::new(0);

/// Two that run, one of them on the network without a way out, one that is being made and one that is being removed.
async fn docker() -> DockerRuntime {
    let one = |id: &str, state: &str, status: &str, network: &str, ports: serde_json::Value| {
        json!({"Id": id, "Names": [format!("/archaic-deploy-{id}")], "Image": "reg.test/x", "State": state, "Status": status,
            "Labels": {LABEL_DEPLOYMENT: id}, "Ports": ports, "HostConfig": {"NetworkMode": network},
            "NetworkSettings": {"Networks": {network: {"IPAddress": "172.30.0.7"}}}})
    };
    let all = json!([
        one(
            "open",
            "running",
            "Up 3 hours",
            "net",
            json!([{"IP": "127.0.0.1", "PrivatePort": 8000, "PublicPort": 8301, "Type": "tcp"}])
        ),
        one("walled", "running", "Up 3 hours", "net-closed", json!([])),
        one("made", "created", "Created", "net", json!([])),
        one(
            "gone",
            "exited",
            "Exited (137) 2 seconds ago",
            "net",
            json!([])
        ),
    ]);
    let inspect = |axum::extract::Path(id): axum::extract::Path<String>| async move {
        match id.as_str() {
            "made" | "gone" => std::future::pending().await,
            // the port that it was to publish: only this says it, and once is enough
            "walled" if ASKED.fetch_add(1, Ordering::SeqCst) == 0 => {
                Json(json!({"Id": id, "State": {"Running": true}, "HostConfig": {"NetworkMode": "net-closed",
                    "PortBindings": {"8000/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8300"}]}}})).into_response()
            }
            // of one that runs the list has said all
            _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    };
    let app = Router::new()
        .route("/containers/json", get(move || async move { Json(all) }))
        .route("/containers/{id}/json", get(inspect));
    let app = Router::new().nest("/v{version}", app.clone()).merge(app);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    DockerRuntime::connect_http(&addr)
        .unwrap()
        .with_network("net")
}

#[tokio::test]
async fn whoever_asks_for_what_runs_does_not_wait_for_what_docker_holds() {
    let d = docker().await;
    let t = Instant::now();
    d.running().await.unwrap();
    let mut all = d.running().await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    all.sort_by(|a, b| a.id.0.cmp(&b.id.0));
    let of: Vec<_> = all
        .iter()
        .map(|c| {
            (
                c.id.0.as_str(),
                c.state,
                c.port,
                c.address.map(|a| a.to_string()),
            )
        })
        .collect();
    let walled = format!("172.30.0.7:{CONTAINER_PORT}");
    let run = ContainerState::Running;
    assert_eq!(
        of,
        [
            ("open", run, Some(8301), None),
            ("walled", run, Some(8300), Some(walled))
        ]
    );

    // The heartbeat needs all of them. What Docker does not say in time is told from its list.
    let all = tokio::time::timeout(Duration::from_secs(8), d.list_managed()).await;
    let all = all.expect("in time").unwrap();
    let state = |id: &str| all.iter().find(|c| c.id.0 == id).unwrap().state;
    assert_eq!(state("open"), ContainerState::Running);
    assert_eq!(state("made"), ContainerState::Exited { code: -1 });
    assert_eq!(state("gone"), ContainerState::Exited { code: 137 });
}
