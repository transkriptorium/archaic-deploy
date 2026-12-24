use std::sync::{Arc, Mutex};

use archaic_deploy_core::{
    Closed, ContainerId, ContainerRuntime, ContainerSpec, ContainerState, LABEL_DEPLOYMENT,
    LABEL_FLEET, Mount,
};
use archaic_deploy_docker::DockerRuntime;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

type Calls = Arc<Mutex<Vec<(String, String, Value)>>>;

/// A mock Docker Engine: routes on method and path after the `/v1.xx` prefix.
async fn serve() -> (DockerRuntime, Calls) {
    async fn handle(
        State(calls): State<Calls>,
        m: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        // bollard adds a `/v1.xx` prefix on some versions; accept both.
        let full = uri.path();
        let path = match full.strip_prefix("/v") {
            Some(rest) => rest.find('/').map_or("", |n| &rest[n..]).to_string(),
            None => full.to_string(),
        };
        let mut json_body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        // A pull has no body; record its credentials header in that slot instead.
        if let Some(auth) = headers.get("x-registry-auth") {
            json_body = Value::String(auth.to_str().unwrap().into());
        }
        calls.lock().unwrap().push((
            m.to_string(),
            format!("{path}?{}", uri.query().unwrap_or("")),
            json_body.clone(),
        ));
        let q = uri.query().unwrap_or("").to_string();
        match (m.as_str(), path.as_str()) {
            ("POST", "/containers/create") if q.contains("name=noimage") => {
                (StatusCode::NOT_FOUND, axum::Json(json!({"message": "No such image: nope:1"}))).into_response()
            }
            ("POST", "/containers/create") => (
                StatusCode::CREATED,
                axum::Json(json!({"Id": "abc", "Warnings": []})),
            )
                .into_response(),
            ("POST", "/containers/abc/start") => StatusCode::NO_CONTENT.into_response(),
            ("GET", "/images/reg.test/there:1/json") => axum::Json(json!({"Id": "sha256:1"})).into_response(),
            ("GET", "/images/reg.test/broken:1/json") => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            ("GET", p) if p.starts_with("/images/") => {
                (StatusCode::NOT_FOUND, axum::Json(json!({"message": "No such image"}))).into_response()
            }
            ("POST", "/images/create") if q.contains("denied") => {
                "{\"status\":\"Pulling\"}\n{\"error\":\"denied\",\"errorDetail\":{\"message\":\"denied\"}}\n".into_response()
            }
            ("POST", "/images/create") => "{\"status\":\"Pulling\"}\n{\"status\":\"Downloaded\"}\n".into_response(),
            ("GET", "/networks/racing") if !calls.lock().unwrap().iter().any(|c| c.1.starts_with("/networks/create")) => {
                (StatusCode::NOT_FOUND, axum::Json(json!({"message": "no such network"}))).into_response()
            }
            ("GET", "/networks/racing") => {
                axum::Json(json!({"Name": "racing", "Options": {"com.docker.network.bridge.enable_icc": "false"}})).into_response()
            }
            ("POST", "/networks/create") if json_body["Name"] == "racing" => {
                (StatusCode::CONFLICT, axum::Json(json!({"message": "network with name racing already exists"}))).into_response()
            }
            ("GET", "/containers/archaic-deploy-fleetb/json") => axum::Json(json!({"Id": "fb", "Config": {"Labels": {"archaic-deploy.deployment": "fleetb", "archaic-deploy.fleet": "fleet-b"}}, "State": {"Running": true}})).into_response(),
            ("GET", "/networks/leaky-closed") => axum::Json(json!({"Name": "leaky-closed", "Internal": false, "Options": {"com.docker.network.bridge.enable_icc": "false"}})).into_response(),
            ("GET", "/networks/open") => axum::Json(json!({"Name": "open", "Options": {}})).into_response(),
            ("POST", "/networks/create") => {
                (StatusCode::CREATED, axum::Json(json!({"Id": "n1", "Warning": ""}))).into_response()
            }
            ("POST", "/containers/stopped/stop") => StatusCode::NOT_MODIFIED.into_response(),
            ("DELETE", "/containers/stopped") => StatusCode::NO_CONTENT.into_response(),
            ("GET", "/containers/foreign/json") => {
                axum::Json(json!({"Id": "foreign", "Config": {"Labels": {}}, "State": {"Running": true}})).into_response()
            }
            ("GET", "/containers/archaic-deploy-ours/json") => axum::Json(json!({"Id": "x", "Config": {"Labels": {"archaic-deploy.deployment": "ours"}}, "State": {"Running": true}})).into_response(),
            ("GET", "/containers/fresh/json") => axum::Json(json!({"Id": "fresh", "State": {"Running": false, "ExitCode": 0, "Status": "created"}})).into_response(),
            ("GET", "/containers/run1/stats") => axum::Json(json!({
                "cpu_stats": {"cpu_usage": {"total_usage": 250}, "system_cpu_usage": 1000},
                "memory_stats": {"usage": 300 * 1024 * 1024, "stats": {"inactive_file": 1, "total_inactive_file": 100 * 1024 * 1024}}
            })).into_response(),
            ("GET", "/containers/run1/top") => axum::Json(json!({"Titles": ["UID", "PID", "CMD"], "Processes": [["root", "4711", "serve"], ["root", "4712", "serve"]]})).into_response(),
            ("GET", "/containers/run1/json") => axum::Json(json!({"Id": "run1", "State": {"Running": true, "StartedAt": "2024-02-29T12:30:01.5Z"}})).into_response(),
            ("GET", "/containers/slow/stats") => {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                StatusCode::OK.into_response()
            }
            ("GET", "/containers/json") if !q.contains("deployment") => axum::Json(json!([
                {"Id": "run1", "Names": ["/pool-1"], "Labels": {}, "Ports": [
                    {"IP": "127.0.0.1", "PrivatePort": 8000, "PublicPort": 8001, "Type": "tcp"},
                    {"IP": "::1", "PrivatePort": 8000, "PublicPort": 8001, "Type": "tcp"},
                    {"PrivatePort": 9000, "Type": "tcp"}]},
                {"Id": "gone", "Names": ["/just-stopped"]},
                {"Id": "slow", "Names": ["/slow"]}
            ])).into_response(),
            ("POST", "/containers/abc/stop") => StatusCode::NO_CONTENT.into_response(),
            ("DELETE", "/containers/abc") => StatusCode::NO_CONTENT.into_response(),
            ("GET", "/containers/run/json") => {
                axum::Json(json!({"Id": "run", "State": {"Running": true, "ExitCode": 0}}))
                    .into_response()
            }
            ("GET", "/containers/dead/json") => {
                axum::Json(json!({"Id": "dead", "State": {"Running": false, "ExitCode": 137}, "HostConfig": {"PortBindings": {"8000/tcp": [{"HostIp": "10.0.0.5", "HostPort": "8304"}]}}}))
                    .into_response()
            }
            ("GET", "/containers/shut/json") => axum::Json(json!({"Id": "shut", "State": {"Running": true},
                "HostConfig": {"NetworkMode": "nodes-closed", "PortBindings": {"8000/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8300"}]}},
                "NetworkSettings": {"Ports": {"8000/tcp": null}, "Networks": {"nodes-closed": {"IPAddress": "172.29.0.2"}}}})).into_response(),
            ("GET", "/containers/json") => axum::Json(json!([
                {"Id": "run", "Image": "img:1", "Labels": {"archaic-deploy.deployment": "qwen", "archaic-deploy.spec-hash": "h1"}},
                {"Id": "dead", "Labels": {"archaic-deploy.deployment": "pero"}},
                {"Id": "shut", "Labels": {"archaic-deploy.deployment": "closed"}, "Ports": [{"PrivatePort": 8000, "Type": "tcp"}]}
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
        cpu_only: false,
        mounts: vec![
            Mount {
                host_path: "/m".into(),
                container_path: "/models".into(),
                read_only: true,
                scratch: false,
            },
            Mount {
                host_path: "/w".into(),
                container_path: "/work".into(),
                read_only: false,
                scratch: false,
            },
        ],
        closed: None,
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
        hc.get("NetworkMode").is_none(),
        "no network unless configured"
    );
    assert!(b["ExposedPorts"].get("8000/tcp").is_some());
    assert!(
        calls
            .iter()
            .any(|c| c.0 == "POST" && c.1.starts_with("/containers/abc/start"))
    );
    // the name is checked for a stale container first (404 here: none)
    assert_eq!(calls[0].0, "GET");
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
            ("pero".to_string(), ContainerState::Exited { code: 137 }),
            ("closed".to_string(), ContainerState::Running)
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

#[tokio::test]
async fn stop_of_an_already_stopped_container_still_removes() {
    let (rt, calls) = serve().await;
    rt.stop(&ContainerId("stopped".into())).await.unwrap();
    assert_eq!(calls.lock().unwrap()[1].0, "DELETE");
}

#[tokio::test]
async fn start_refuses_to_replace_a_foreign_container() {
    let (rt, calls) = serve().await;
    let err = rt
        .start(&ContainerSpec {
            name: "foreign".into(),
            ..spec()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, archaic_deploy_core::HostError::Refused(m) if m.contains("not managed")));
    assert!(calls.lock().unwrap().iter().all(|c| c.0 != "DELETE"));
}

#[tokio::test]
async fn start_replaces_our_own_stale_container() {
    let (rt, calls) = serve().await;
    rt.start(&ContainerSpec {
        name: "archaic-deploy-ours".into(),
        ..spec()
    })
    .await
    .unwrap();
    assert!(calls.lock().unwrap().iter().any(|c| c.0 == "DELETE"));
}

#[tokio::test]
async fn created_is_not_a_clean_exit() {
    let (rt, _) = serve().await;
    assert_eq!(
        rt.state(&ContainerId("fresh".into())).await.unwrap(),
        ContainerState::Exited { code: -1 }
    );
}

#[tokio::test]
async fn a_missing_image_is_refused() {
    let (rt, _) = serve().await;
    let err = rt
        .start(&ContainerSpec {
            name: "noimage".into(),
            ..spec()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, archaic_deploy_core::HostError::Refused(m) if m.contains("No such image"))
    );
}

#[tokio::test]
async fn docker_list_managed_fills_labels() {
    let (rt, _) = serve().await;
    let list = rt.list_managed().await.unwrap();
    assert_eq!(list[0].image, "img:1");
    // it does not run, so Docker lists no port of it: this is the one it was made with
    assert_eq!(list[1].port, Some(8304));
    assert_eq!(list[1].port_ip, Some("10.0.0.5".parse().unwrap()));
    assert_eq!(list[0].labels["archaic-deploy.spec-hash"], "h1");
    assert!(list[1].labels.contains_key(LABEL_DEPLOYMENT) && list[1].image.is_empty());
}

#[tokio::test]
async fn a_cpu_only_spec_asks_for_no_device() {
    let (rt, calls) = serve().await;
    rt.start(&ContainerSpec {
        cpu_only: true,
        ..spec()
    })
    .await
    .unwrap();
    let calls = calls.lock().unwrap();
    let create = calls
        .iter()
        .find(|c| c.1.starts_with("/containers/create"))
        .unwrap();
    assert!(create.2["HostConfig"].get("DeviceRequests").is_none());
}

#[tokio::test]
async fn started_containers_join_the_isolated_network() {
    let (rt, calls) = serve().await;
    let rt = rt.with_network("archaic-deploy-node");
    rt.start(&spec()).await.unwrap();
    rt.start(&spec()).await.unwrap();
    let calls = calls.lock().unwrap();
    let made: Vec<_> = calls
        .iter()
        .filter(|c| c.0 == "POST" && c.1.starts_with("/networks/create"))
        .collect();
    assert_eq!(made.len(), 1, "created once, on first use: {calls:?}");
    assert_eq!(made[0].2["Name"], "archaic-deploy-node");
    assert_eq!(made[0].2["Driver"], "bridge");
    assert_eq!(
        made[0].2["Options"]["com.docker.network.bridge.enable_icc"],
        "false"
    );
    let creates: Vec<_> = calls
        .iter()
        .filter(|c| c.1.starts_with("/containers/create"))
        .collect();
    assert_eq!(creates.len(), 2);
    for c in creates {
        assert_eq!(c.2["HostConfig"]["NetworkMode"], "archaic-deploy-node");
    }
}

#[tokio::test]
async fn a_network_that_lets_containers_talk_is_refused() {
    let (rt, calls) = serve().await;
    let rt = rt.with_network("open");
    let e = rt.start(&spec()).await.unwrap_err();
    assert!(e.to_string().contains("enable_icc"), "{e}");
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.1.starts_with("/containers/create"))
    );
}

#[tokio::test]
async fn pull_creates_the_image_with_credentials() {
    let (rt, calls) = serve().await;
    let rt = rt.with_auth("u", "p");
    let image = format!("reg.test/archaic/x@sha256:{}", "a".repeat(64));
    rt.pull(&image).await.unwrap();
    {
        let calls = calls.lock().unwrap();
        let pull = calls
            .iter()
            .find(|c| c.1.starts_with("/images/create"))
            .unwrap();
        assert_eq!(pull.0, "POST");
        assert!(pull.1.contains("fromImage=reg.test"), "{}", pull.1);
        assert!(
            pull.2.as_str().is_some_and(|a| !a.is_empty()),
            "credentials header sent"
        );
    }
    // An error inside the progress stream fails the pull.
    assert!(rt.pull("reg.test/denied:1").await.is_err());
}

#[tokio::test]
async fn a_network_created_meanwhile_counts_as_existing() {
    let (rt, calls) = serve().await;
    let rt = rt.with_network("racing");
    rt.start(&spec()).await.unwrap();
    let calls = calls.lock().unwrap();
    let nets: Vec<_> = calls
        .iter()
        .filter(|c| c.1.starts_with("/networks"))
        .map(|c| c.0.as_str())
        .collect();
    assert_eq!(nets, ["GET", "POST", "GET"], "inspect, 409, inspect again");
}

#[tokio::test]
async fn start_never_replaces_another_fleets_container() {
    let (rt, calls) = serve().await;
    let rt = rt.with_network("archaic-deploy-node");
    let mut s = spec();
    s.name = "archaic-deploy-fleetb".into();
    s.labels.insert(LABEL_FLEET.into(), "fleet-a".into());
    let e = rt.start(&s).await.unwrap_err();
    assert!(e.to_string().contains("not managed"), "{e}");
    assert!(!calls.lock().unwrap().iter().any(|c| c.0 == "DELETE"));
}

#[tokio::test]
async fn an_agent_restart_replaces_a_container_of_another_fleet_label() {
    // Agent and local runtimes have no network: a crash-restart works as in 0.1.0.
    let (rt, calls) = serve().await;
    let mut s = spec();
    s.name = "archaic-deploy-fleetb".into();
    s.labels.insert(LABEL_FLEET.into(), "fleet-a".into());
    rt.start(&s).await.unwrap();
    let calls = calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|c| c.0 == "DELETE" && c.1.starts_with("/containers/archaic-deploy-fleetb"))
    );
    assert!(calls.iter().any(|c| c.1.starts_with("/containers/create")));
}

#[tokio::test]
async fn readings_tell_every_running_container_and_change_none() {
    use archaic_deploy_core::ReadContainers;
    let (d, calls) = serve().await;
    let t = std::time::Instant::now();
    let all = d.readings(None, true).await.unwrap();
    assert!(t.elapsed().as_secs() < 8, "a slow one is left in time");
    let r = &all[0];
    assert_eq!((r.figures.name.as_str(), r.id.as_str()), ("pool-1", "run1"));
    let ports: Vec<_> = r
        .figures
        .ports
        .iter()
        .map(|p| (p.ip.unwrap().to_string(), p.port, p.protocol.as_str()))
        .collect();
    assert_eq!(
        ports,
        [
            ("127.0.0.1".into(), 8001, "tcp"),
            ("::1".into(), 8001, "tcp")
        ],
        "published ones only"
    );
    assert_eq!(
        r.figures.ram_mib,
        Some(200),
        "as docker stats: without files the kernel can drop"
    );
    assert_eq!(r.figures.started_at, Some(1_709_209_801));
    assert_eq!(r.cpu, Some((250, 1_000)));
    assert_eq!(r.pids.as_deref(), Some(&[4711, 4712][..]));
    // it went away between the list and the questions, and the last one does not answer: their names, and the rest stays
    for (r, name) in all[1..].iter().zip(["just-stopped", "slow"]) {
        assert_eq!(r.figures.name, name);
        assert_eq!((r.figures.ram_mib, r.cpu, &r.pids), (None, None, &None));
    }
    assert_eq!(
        d.readings(Some("fleet-a"), false).await.unwrap()[0].pids,
        None
    );
    let calls = calls.lock().unwrap();
    assert!(calls.iter().all(|c| c.0 == "GET"));
    let lists: Vec<_> = calls
        .iter()
        .filter(|c| c.1.starts_with("/containers/json"))
        .collect();
    assert!(
        !lists[0].1.contains("fleet") && lists[1].1.contains("archaic-deploy.fleet%3Dfleet-a"),
        "{lists:?}"
    );
}

fn closed(closed: Closed) -> ContainerSpec {
    ContainerSpec {
        closed: Some(closed),
        cpu_only: true,
        mounts: vec![],
        ..spec()
    }
}

#[tokio::test]
async fn a_closed_container_is_created_with_all_its_walls() {
    let (rt, calls) = serve().await;
    let rt = rt.with_network("nodes");
    rt.start(&closed(Closed::Builder)).await.unwrap();
    rt.start(&closed(Closed::Publisher)).await.unwrap();
    let calls = calls.lock().unwrap();
    let made: Vec<_> = calls
        .iter()
        .filter(|c| c.1.starts_with("/containers/create"))
        .map(|c| &c.2)
        .collect();
    let hc = &made[0]["HostConfig"];
    assert_eq!(made[0]["User"], "2000008300:2000008300");
    assert_eq!(hc["ReadonlyRootfs"], true);
    assert_eq!(hc["CapDrop"], json!(["ALL"]));
    assert_eq!(hc["SecurityOpt"], json!(["no-new-privileges"]));
    assert_eq!(hc["Memory"], 18944_i64 << 20);
    assert_eq!(hc["MemorySwap"], hc["Memory"]);
    assert_eq!(hc["PidsLimit"], 2048);
    assert_eq!(hc["NanoCpus"], 4_000_000_000_i64);
    assert_eq!(
        hc["Tmpfs"],
        json!({"/work": "rw,exec,nosuid,nodev,size=2048m,mode=0700,uid=2000008300,gid=2000008300"})
    );
    assert_eq!(hc["NetworkMode"], "nodes-closed");
    assert!(hc["DeviceRequests"].is_null());

    // the publisher pushes, so it is where the others are
    let hc = &made[1]["HostConfig"];
    assert_eq!(hc["NetworkMode"], "nodes");
    assert_eq!(hc["ReadonlyRootfs"], true);
    assert!(hc["Tmpfs"].is_null());

    let nets: Vec<_> = calls
        .iter()
        .filter(|c| c.0 == "POST" && c.1.starts_with("/networks/create"))
        .map(|c| (c.2["Name"].clone(), c.2["Internal"].clone()))
        .collect();
    assert_eq!(
        nets,
        [
            (json!("nodes-closed"), json!(true)),
            (json!("nodes"), Value::Null)
        ]
    );
}

#[tokio::test]
async fn an_open_container_is_created_as_before() {
    let (rt, calls) = serve().await;
    rt.start(&spec()).await.unwrap();
    let calls = calls.lock().unwrap();
    let create = calls
        .iter()
        .find(|c| c.1.starts_with("/containers/create"))
        .unwrap();
    assert!(create.2["User"].is_null());
    for k in [
        "ReadonlyRootfs",
        "CapDrop",
        "SecurityOpt",
        "Memory",
        "MemorySwap",
        "PidsLimit",
        "NanoCpus",
        "Tmpfs",
    ] {
        assert!(create.2["HostConfig"][k].is_null(), "{k}");
    }
}

#[tokio::test]
async fn a_closed_container_starts_nowhere_without_its_network() {
    let (rt, calls) = serve().await;
    // a host without networks of its own, as an agent
    assert!(rt.start(&closed(Closed::Function)).await.is_err());
    // one of that name leads out
    let rt = rt.with_network("leaky");
    let e = rt.start(&closed(Closed::Function)).await.unwrap_err();
    assert!(e.to_string().contains("leaky-closed"), "{e}");
    // no port, so no user of its own
    let rt = rt.with_network("nodes");
    let bare = ContainerSpec {
        publish: None,
        ..closed(Closed::Function)
    };
    assert!(rt.start(&bare).await.is_err());
    let calls = calls.lock().unwrap();
    assert!(!calls.iter().any(|c| c.1.starts_with("/containers/create")));
}

/// Docker publishes nothing on a network without a way out, so the list says the port it was made for and where it really is.
#[tokio::test]
async fn a_container_without_a_way_out_is_listed_with_its_address() {
    let (rt, _) = serve().await;
    let all = rt.with_network("nodes").list_managed().await.unwrap();
    let c = all
        .iter()
        .find(|c| c.deployment.as_ref() == "closed")
        .unwrap();
    assert_eq!(c.port, Some(8300));
    assert_eq!(c.port_ip, Some("127.0.0.1".parse().unwrap()));
    assert_eq!(c.address, Some("172.29.0.2:8000".parse().unwrap()));
    assert!(
        all.iter()
            .filter(|c| c.deployment.as_ref() != "closed")
            .all(|c| c.address.is_none())
    );
}

/// Asked before an old container is stopped: what is not there would be known only when it is gone.
#[tokio::test]
async fn an_image_that_is_not_there_is_said_before_the_start() {
    let (rt, calls) = serve().await;
    let of = |image: &str| {
        serde_json::from_value::<ContainerSpec>(
            json!({"name": "archaic-deploy-a", "image": image, "args": [], "env": {},
            "labels": {}, "publish": null, "gpu": 0, "mounts": []}),
        )
        .unwrap()
    };
    rt.takes(&of("reg.test/there:1")).await.unwrap();
    let e = rt.takes(&of("reg.test/gone:1")).await.unwrap_err();
    assert!(e.to_string().contains("docker pull reg.test/gone:1"), "{e}");
    // Docker's own trouble is no word about the image
    let e = rt.takes(&of("reg.test/broken:1")).await.unwrap_err();
    assert!(!e.to_string().contains("not on the machine"), "{e}");
    assert!(calls.lock().unwrap().iter().all(|c| c.0 == "GET"));
}
