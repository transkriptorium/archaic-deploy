mod support;

use std::os::unix::fs::PermissionsExt;

use archaic_deploy_fleet::{Fingerprint, Secret};
use archaic_deploy_node::{NodeState, pair};
use support::{control, paired_state, temp_dir};

#[tokio::test]
async fn pair_writes_the_control_pin_and_a_private_key() {
    let c = control().await;
    let secret = Secret::generate();
    let bundle = c.bundle(&secret);
    let dir = temp_dir("pair-ok");
    let (pin, _) = tokio::join!(pair(&bundle, &dir, 0), c.pair_once(secret));
    let pin = pin.unwrap();
    assert_eq!(pin.fleet, "fleet-a");
    let json = std::fs::read_to_string(dir.join("control.json")).unwrap();
    assert!(json.contains(&c.id.fingerprint().to_string()), "{json}");
    let mode = |f: &str| std::fs::metadata(dir.join(f)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("node.key"), 0o600);
    assert_eq!(mode("control.json"), 0o600);
    let state = NodeState::load(&dir).unwrap();
    assert_eq!(state.control, pin);
    // A second pairing needs an explicit unpair first.
    let again = pair(&bundle, &dir, 0).await.unwrap_err();
    assert!(again.contains("already paired"), "{again}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn pair_against_a_control_with_another_key_fails_and_writes_nothing() {
    let c = control().await;
    let secret = Secret::generate();
    // The bundle pins a key the control does not hold.
    let wrong = Fingerprint::try_new(format!("sha256:{}", "a".repeat(64))).unwrap();
    let bundle = swap_pin(&c, &secret, wrong);
    let dir = temp_dir("pair-wrong-key");
    let (r, ()) = tokio::join!(pair(&bundle, &dir, 0), c.pair_once(secret));
    assert!(r.unwrap_err().contains("TLS"), "pinned key mismatch");
    assert!(!dir.exists());
}

fn swap_pin(c: &support::Control, secret: &Secret, fp: Fingerprint) -> String {
    archaic_deploy_fleet::Bundle {
        control: c.addr.clone(),
        control_fp: fp,
        node: archaic_deploy_core::types::HostName::try_new("node1".to_string()).unwrap(),
        secret: secret.clone(),
        expires_at: u64::MAX,
    }
    .encode()
}

#[tokio::test]
async fn pair_with_a_refused_secret_writes_nothing() {
    let c = control().await;
    let bundle = c.bundle(&Secret::generate());
    let dir = temp_dir("pair-refused");
    // The control expects a different secret.
    let (r, ()) = tokio::join!(pair(&bundle, &dir, 0), c.pair_once(Secret::generate()));
    assert!(r.unwrap_err().contains("403"), "refused");
    assert!(!dir.exists());
}

#[tokio::test]
async fn run_without_a_pin_refuses_to_start() {
    let dir = temp_dir("unpaired");
    std::fs::create_dir_all(&dir).unwrap();
    let e = NodeState::load(&dir).unwrap_err();
    assert_eq!(e, "not paired: run archaic-deploy-node pair <bundle>");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn registry_auth_file_readable_by_group_is_refused() {
    let p = std::env::temp_dir().join(format!("node-auth-{}", std::process::id()));
    std::fs::write(&p, "user:pw\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
    let e = archaic_deploy_node::read_registry_auth(&p).unwrap_err();
    assert!(e.contains("readable by group or others"), "{e}");
    assert!(!e.contains("user:pw"));
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        archaic_deploy_node::read_registry_auth(&p).unwrap(),
        "user:pw"
    );
    std::fs::remove_file(p).unwrap();
}

#[tokio::test]
async fn unpair_stop_stops_only_this_fleets_containers() {
    let c = control().await;
    let dir = temp_dir("unpair");
    paired_state(&dir, &c);
    let host = support::FakeHost::default();
    archaic_deploy_node::unpair(&dir, Some(&host))
        .await
        .unwrap();
    assert_eq!(*host.stopped.lock().unwrap(), ["mine"]);
    assert!(!dir.join("control.json").exists() && !dir.join("node.key").exists());
    // Without a pin there is no fleet to stop for: refuse, stop nothing.
    let e = archaic_deploy_node::unpair(&dir, Some(&host))
        .await
        .unwrap_err();
    assert!(e.contains("not paired"), "{e}");
    assert_eq!(host.stopped.lock().unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn pair_needs_the_pairing_alpn() {
    let c = control().await;
    let secret = Secret::generate();
    let bundle = c.bundle(&secret);
    let dir = temp_dir("pair-alpn");
    // The control's own pairing config, minus its ALPN.
    let mut cfg = (*archaic_deploy_fleet::pairing_server_config(&c.id)).clone();
    cfg.alpn_protocols.clear();
    let serve = async {
        let (tcp, _) = c.listener.accept().await.unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(cfg))
            .accept(tcp)
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(tls);
    };
    let (r, ()) = tokio::join!(pair(&bundle, &dir, 0), serve);
    let e = r.unwrap_err();
    assert!(e.contains("pairing protocol"), "{e}");
    assert!(!dir.exists());
}
