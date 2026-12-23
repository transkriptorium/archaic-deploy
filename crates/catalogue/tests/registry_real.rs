//! Against a real registry. Needs a Docker daemon and the `registry:2` image:
//! `cargo test -p archaic-deploy-catalogue --test registry_real -- --ignored`.

mod support;

use std::process::Command;
use std::time::Duration;

use archaic_deploy_catalogue::{Account, Has, RegistryCfg, RegistryError};
use archaic_deploy_core::Described;
use support::{All, LABEL, description, digest, image, registry};

/// `registry:2` in a container of its own, gone when dropped.
struct Real {
    name: String,
    host: String,
}

impl Drop for Real {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", &self.name])
            .output();
    }
}

impl Real {
    async fn start(env: &[&str]) -> Real {
        let port = support::free_port();
        let r = Real {
            name: format!("archaic-catalogue-test-{}-{port}", std::process::id()),
            host: format!("127.0.0.1:{port}"),
        };
        let publish = format!("{}:5000", r.host);
        let mut args = vec!["run", "-d", "--name", &r.name, "-p", &publish];
        args.extend(env.iter().flat_map(|e| ["-e", *e]));
        args.extend(["--entrypoint", "sh", "registry:2", "-c", START]);
        let out = Command::new("docker").args(&args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(&r.host).await.is_ok() && r.up().await {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the registry did not start");
    }

    /// Docker's proxy takes connections before the registry does.
    async fn up(&self) -> bool {
        let mut c = cfg(self, &["archaic/none"]);
        c.timeout = Duration::from_secs(1);
        !matches!(
            registry(c).all().await,
            Err(RegistryError::Other(_) | RegistryError::Silent)
        )
    }

    async fn push(&self, password: Option<&str>, repo: &str, tag: &str, labels: &[(&str, &str)]) {
        let http = reqwest::Client::new();
        let base = format!("http://{}/v2/{repo}", self.host);
        let send = |r: reqwest::RequestBuilder| async {
            let r = match password {
                Some(p) => r.basic_auth("reader", Some(p)),
                None => r,
            };
            r.send().await.unwrap().error_for_status().unwrap()
        };
        let (config, manifest, layer) = image(labels);
        for b in [config, layer] {
            let up = send(http.post(format!("{base}/blobs/uploads/"))).await;
            let at = up.headers()["location"].to_str().unwrap();
            let at = format!("{at}&digest={}", digest(&b));
            let raw = "application/octet-stream";
            send(http.put(at).header("content-type", raw).body(b)).await;
        }
        let kind = "application/vnd.oci.image.manifest.v1+json";
        let at = format!("{base}/manifests/{tag}");
        send(http.put(at).header("content-type", kind).body(manifest)).await;
    }
}

/// With `HTPASSWD` it asks for a password.
const START: &str = r#"if [ -n "$HTPASSWD" ]; then echo "$HTPASSWD" > /htpasswd; export REGISTRY_AUTH=htpasswd REGISTRY_AUTH_HTPASSWD_REALM=x REGISTRY_AUTH_HTPASSWD_PATH=/htpasswd; fi; exec registry serve /etc/docker/registry/config.yml"#;
/// `reader` with the password `test-only`.
const HTPASSWD: &str =
    "HTPASSWD=reader:$2a$05$GWyOspCadt6G/dFl/L0kXuRJH0HZekwIUFdOZkI4NySHF9z5GrVRa";

fn cfg(r: &Real, repositories: &[&str]) -> RegistryCfg {
    RegistryCfg {
        host: r.host.clone(),
        plain_http: true,
        repositories: repositories.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "needs docker"]
async fn a_real_registry_is_read() {
    let r = Real::start(&[]).await;
    let label = [(LABEL, description("lines"))];
    let label = [(label[0].0, label[0].1.as_str())];
    r.push(None, "archaic/lines", "0.2.0", &label).await;
    r.push(None, "archaic/lines", "latest", &label).await;
    r.push(None, "archaic/plain", "1", &[]).await;
    let l = registry(cfg(&r, &["archaic/lines", "archaic/plain"]))
        .all()
        .await
        .unwrap();
    assert!(l.problems.is_empty(), "{:?}", l.problems);
    assert_eq!(l.images.len(), 2);
    assert_eq!(l.images[0].tags, ["0.2.0", "latest"]);
    assert!(matches!(&l.images[0].described, Described::Yes(_)));
    assert_eq!(l.images[1].described, Described::No);
    // its own words for what is not there, a tag and a whole repository
    let r = registry(cfg(&r, &["archaic/lines", "archaic/none"]));
    let of = |repo: &str, tag: &str| (format!("archaic/{repo}"), tag.to_owned());
    let have = r
        .have(&[of("lines", "latest"), of("lines", "9"), of("none", "1")])
        .await;
    let there = Has::There(l.images[0].digest.clone());
    assert_eq!(have, [there, Has::Gone, Has::Gone]);
}

#[tokio::test]
#[ignore = "needs docker"]
async fn a_real_registry_with_a_password() {
    let r = Real::start(&[HTPASSWD]).await;
    r.push(Some("test-only"), "archaic/lines", "1", &[]).await;
    let mut c = cfg(&r, &["archaic/lines"]);
    assert!(matches!(
        registry(c.clone()).all().await,
        Err(RegistryError::Refused)
    ));
    c.account = Some(Account::new("reader", "test-only"));
    assert_eq!(registry(c).all().await.unwrap().images.len(), 1);
}
