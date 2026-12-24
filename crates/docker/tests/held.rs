//! Docker holds a container while it starts or removes it, and whoever inspects that one waits: seconds as a rule, half a minute when
//! the disk is slow. Nobody who asks for the others may wait with it.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use archaic_deploy_core::{
    CONTAINER_PORT, CombinedHost, ContainerRuntime, ContainerState, HostError, LABEL_DEPLOYMENT,
    LABEL_FLEET,
};
use archaic_deploy_docker::DockerRuntime;
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::get};
use serde_json::json;

/// How often it was asked about `walled`.
static ASKED: AtomicU32 = AtomicU32::new(0);

/// Two that run, one of them on the network without a way out, one that is being made and one that is being removed. Then one that
/// is paused, and one of another fleet.
async fn docker() -> DockerRuntime {
    let one = |id: &str, state: &str, status: &str, network: &str, ports: serde_json::Value| {
        json!({"Id": id, "Names": [format!("/archaic-deploy-{id}")], "Image": "reg.test/x", "State": state, "Status": status,
            "Labels": {LABEL_DEPLOYMENT: id, LABEL_FLEET: if id == "theirs" { "theirs" } else { "ours" }}, "Ports": ports, "HostConfig": {"NetworkMode": network},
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
        one("still", "paused", "Up 3 hours (Paused)", "net", json!([])),
        one("theirs", "running", "Up 3 hours", "net", json!([])),
    ]);
    // as Docker: with the label of a fleet in the question, only those of that fleet
    let list = move |axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
        let (mut all, asked) = (all, q.unwrap_or_default());
        if asked.contains("archaic-deploy.fleet%3Dours") {
            all.as_array_mut().unwrap().pop();
        }
        Json(all)
    };
    let inspect = |axum::extract::Path(id): axum::extract::Path<String>| async move {
        match id.as_str() {
            "made" | "gone" => std::future::pending().await,
            // the port that it was to publish: only this says it, and once is enough
            "walled" if ASKED.fetch_add(1, Ordering::SeqCst) == 0 => {
                Json(json!({"Id": id, "State": {"Running": true}, "HostConfig": {"NetworkMode": "net-closed",
                    "PortBindings": {"8000/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8300"}]}}})).into_response()
            }
            "still" => Json(json!({"Id": id, "State": {"Running": true, "Paused": true}})).into_response(),
            // of one that runs the list has said all
            _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    };
    let app = Router::new()
        .route("/containers/json", get(list))
        .route("/containers/{id}/json", get(inspect));
    at(app).await
}

async fn at(app: Router) -> DockerRuntime {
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
    // as a node has it, beside its cards
    let d = CombinedHost {
        runtime: docker().await,
        gpus: (),
    };
    let t = Instant::now();
    d.running("ours").await.unwrap();
    let mut all = d.running("ours").await.unwrap();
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

/// Docker itself is stuck and does not even give its list. Whoever has a call waiting hears that, before it stops waiting.
#[tokio::test]
async fn a_docker_that_does_not_answer_is_named() {
    let app = Router::new().fallback(|| std::future::pending::<StatusCode>());
    let d = at(app).await;
    let (some, all) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(20), d.running("ours")),
        tokio::time::timeout(Duration::from_secs(20), d.list_managed()),
    );
    for said in [some, all] {
        let Err(HostError::Unreachable(why)) = said.expect("in time") else {
            panic!("it answered")
        };
        assert!(
            why.starts_with("Docker on this machine doesn't answer"),
            "{why}"
        );
    }
}
