//! Needs a local Docker daemon and the busybox image:
//! `cargo test -p archaic-deploy-docker -- --ignored`.
use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

use archaic_deploy_core::{
    Closed, ContainerId, ContainerRuntime, ContainerSpec, ContainerState, LABEL_DEPLOYMENT, Mount,
};
use archaic_deploy_docker::DockerRuntime;
use bollard::{Docker, models::ContainerCreateBody};
use serde_json::{Value, json};

#[tokio::test]
#[ignore = "needs a Docker daemon"]
async fn real_stop_of_a_stopped_container_removes_it() {
    // Created directly: the box under test may have no GPU for the device request.
    let docker = Docker::connect_with_local_defaults().unwrap();
    let body = ContainerCreateBody {
        image: Some("busybox".into()),
        cmd: Some(vec!["sleep".into(), "30".into()]),
        ..Default::default()
    };
    let id = docker.create_container(None, body).await.unwrap().id;
    docker.start_container(&id, None).await.unwrap();
    docker.stop_container(&id, None).await.unwrap(); // now stopped: the next stop answers 304
    let rt = DockerRuntime::connect_local().unwrap();
    let id = ContainerId(id);
    assert!(matches!(
        rt.state(&id).await.unwrap(),
        ContainerState::Exited { .. }
    ));
    rt.stop(&id).await.unwrap();
    rt.stop(&id).await.unwrap(); // gone: 404
    assert_eq!(rt.state(&id).await.unwrap(), ContainerState::Missing);
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(out.status.success(), "docker {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Takes away what the test started, also when it fails.
struct Gone(Vec<Vec<String>>);
impl Gone {
    fn add(&mut self, args: &[&str]) {
        self.0.push(args.iter().map(|a| a.to_string()).collect());
    }
}
impl Drop for Gone {
    fn drop(&mut self) {
        for args in self.0.iter().rev() {
            let _ = Command::new("docker").args(args).output();
        }
    }
}

/// `image` as `closed`, started by the runtime itself with the walls of its own table, and its address once it answers.
async fn started(
    rt: &DockerRuntime,
    gone: &mut Gone,
    closed: Closed,
    image: &str,
    more: &[String],
    key: Option<&str>,
) -> String {
    let name = format!("glue-walls-{}-{}", closed.as_str(), std::process::id());
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let mut args = vec!["8000".to_string()];
    args.extend_from_slice(more);
    let mount = |k: &str| Mount {
        host_path: k.into(),
        container_path: "/run/secrets/receipt".into(),
        read_only: true,
        scratch: false,
    };
    let spec = ContainerSpec {
        name: name.clone(),
        image: image.into(),
        args,
        env: BTreeMap::new(),
        labels: [(LABEL_DEPLOYMENT.to_string(), name.clone())].into(),
        publish: Some(([127, 0, 0, 1].into(), port, 8000)),
        gpu: 0,
        cpu_only: true,
        mounts: key.map(mount).into_iter().collect(),
        closed: Some(closed),
    };
    gone.add(&["rm", "-f", "-v", &name]);
    let id = rt.start(&spec).await.unwrap();
    // the image looks at its walls itself, and ends when one is missing
    let entry = docker(&["inspect", "-f", "{{json .Config.Entrypoint}}", &name]);
    assert!(entry.contains("--closed"), "{image}: {entry}");
    let nets = "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}";
    for _ in 0..100 {
        let ip = docker(&["inspect", "-f", nets, &name]);
        let at = format!("http://{ip}:8000");
        if let Ok(r) = reqwest::get(format!("{at}/health")).await
            && r.status() == 200
        {
            let w = closed.walls();
            println!("{} starts with {w:?} as {:?}", closed.as_str(), spec.user());
            return at;
        }
        let state = rt.state(&id).await.unwrap();
        assert_eq!(
            state,
            ContainerState::Running,
            "{:?}",
            rt.logs(&id, 5).await
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("{image} does not answer: {:?}", rt.logs(&id, 5).await);
}

/// The files of a function `name` that gives how many bytes of the input `kind` it got.
fn function(name: &str, takes: &str, gives: &str) -> Value {
    let lib = format!(
        "use archaic_glue::GlueError;\nuse serde_json::{{Value, json}};\narchaic_glue::params!();\n\
         #[archaic_glue::function(name = \"{name}\")]\n\
         pub fn run({takes}, params: &Params) -> Result<Value, GlueError> {{\n    Ok(json!([{gives}, params.factor]))\n}}\n"
    );
    let toml = format!(
        "[package]\nname = \"glue-{}\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\n\
         archaic-glue.workspace = true\narchaic-ports.workspace = true\nserde_json.workspace = true\n\n[lints.rust]\nunsafe_code = \"forbid\"\n",
        name.replace('_', "-")
    );
    let schema = json!({
        "type": "object", "additionalProperties": false, "required": ["factor"],
        "properties": {"factor": {"type": "number"}}
    });
    json!({"src/lib.rs": lib, "Cargo.toml": toml, "params.schema.json": schema.to_string()})
}

/// Every kind of closed container with the real image that belongs in it: it starts with the walls of the table, finds them good itself, and does its work.
/// Those of the functions are made here, by the builder and the publisher.
/// `GLUE_BUILDER=<image> GLUE_PUBLISHER=<image> cargo test -p archaic-deploy-docker -- --ignored the_real_images`, the images from archaic-recipes' images/glue.
#[tokio::test]
#[ignore = "needs a Docker daemon, registry:2 and the images GLUE_BUILDER and GLUE_PUBLISHER"]
async fn the_real_images_do_their_work_behind_the_walls() {
    let of = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} names no image"));
    let (builder, publisher) = (of("GLUE_BUILDER"), of("GLUE_PUBLISHER"));
    let http = reqwest::Client::new();
    let network = format!("glue-walls-{}", std::process::id());
    let rt = DockerRuntime::connect_local()
        .unwrap()
        .with_network(network.clone());
    let mut gone = Gone(vec![]);
    gone.add(&["network", "rm", &network]);
    gone.add(&["network", "rm", &format!("{network}-closed")]);
    let key = std::env::temp_dir().join(format!("{network}.key"));
    std::fs::write(&key, "k".repeat(44)).unwrap();
    let key = key.to_str().unwrap();

    // Outside, as a real one: the containers of a node don't reach each other. The publisher takes it by the machine's address on Docker's own bridge.
    let bridge = docker(&[
        "network",
        "inspect",
        "bridge",
        "-f",
        "{{(index .IPAM.Config 0).Gateway}}",
    ]);
    let (here, there) = ("127.0.0.1::5000", format!("{bridge}::5000"));
    let reg = docker(&["run", "-d", "-p", here, "-p", &there, "registry:2"]);
    gone.add(&["rm", "-f", "-v", &reg]);
    let ports = docker(&["port", &reg, "5000"]);
    let at = |ip: &str| {
        ports
            .lines()
            .find(|l| l.starts_with(ip))
            .unwrap()
            .to_string()
    };
    let (outside, inside) = (at("127.0.0.1"), format!("{}/archaic", at(&bridge)));

    let b = started(&rt, &mut gone, Closed::Builder, &builder, &[], Some(key)).await;
    let more = ["--registry".to_string(), inside, "--plain-http".into()];
    let p = started(
        &rt,
        &mut gone,
        Closed::Publisher,
        &publisher,
        &more,
        Some(key),
    )
    .await;

    let image = "image.bytes().map_err(GlueError::failed)?.len()";
    for (closed, files) in [
        (
            Closed::Function,
            function("walls_page", "page: Value", "page.to_string().len()"),
        ),
        (
            Closed::ImageFunction,
            function("walls_image", "image: archaic_ports::ImageRef", image),
        ),
    ] {
        // built, by its walls' memory and processes
        let asked = json!({"files": files});
        let r = http
            .post(format!("{b}/build"))
            .json(&asked)
            .send()
            .await
            .unwrap();
        let events = r.text().await.unwrap();
        let done = events
            .split("event: result\ndata: ")
            .nth(1)
            .unwrap_or(&events);
        let done: Value = serde_json::from_str(done.trim()).unwrap();
        assert_eq!(done["ok"], true, "{events}");
        let print = done["fingerprint"].as_str().unwrap();
        let r = http
            .get(format!("{b}/program/{print}"))
            .send()
            .await
            .unwrap();
        let receipt = r.headers()["x-receipt"].clone();
        let program = r.bytes().await.unwrap();
        // pushed
        let push = http
            .post(format!("{p}/publish"))
            .header("x-receipt", receipt);
        let said = push
            .body(program)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let said: Value = serde_json::from_str(&said).unwrap();
        // why it failed is only in the publisher's log
        let log = || {
            let name = format!("glue-walls-publisher-{}", std::process::id());
            let out = Command::new("docker").args(["logs", &name]).output();
            String::from_utf8_lossy(&out.unwrap().stderr).into_owned()
        };
        let image = said["image"].as_str();
        let image = image.unwrap_or_else(|| panic!("{said} {}", log()));
        let image = format!("{outside}/{}", image.split_once('/').unwrap().1);
        gone.add(&["rmi", &image]);
        rt.pull(&image).await.unwrap();
        // and called
        let f = started(&rt, &mut gone, closed, &image, &[], None).await;
        let call = http.post(format!("{f}/run"));
        let call = match closed {
            Closed::ImageFunction => {
                let part = |n: &str, v: &str| {
                    format!("--B\r\nContent-Disposition: form-data; name=\"{n}\"\r\n\r\n{v}\r\n")
                };
                let big = "x".repeat(5 << 20);
                let form =
                    part("params", r#"{"factor": 0.5}"#) + &part("image", &big) + "--B--\r\n";
                call.header("content-type", "multipart/form-data; boundary=B")
                    .body(form)
            }
            _ => call
                .header("x-params", r#"{"factor": 0.5}"#)
                .body(r#"{"page": [1, 2]}"#),
        };
        let r = call.send().await.unwrap().text().await.unwrap();
        let bytes = if closed == Closed::ImageFunction {
            5 << 20
        } else {
            5
        };
        assert_eq!(
            serde_json::from_str::<Value>(&r).unwrap(),
            json!({"out": [bytes, 0.5]}),
            "{r}"
        );
        println!("{} did its work: {r}", closed.as_str());
    }
    let _ = std::fs::remove_file(key);
}
