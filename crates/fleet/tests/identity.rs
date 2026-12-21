use std::os::unix::fs::PermissionsExt;

use archaic_deploy_fleet::{Fingerprint, Identity};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};

fn cert_for(key: &KeyPair, cn: &str) -> Vec<u8> {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, cn);
    params.self_signed(key).unwrap().der().to_vec()
}

#[test]
fn fingerprint_is_sha256_of_spki_not_of_the_certificate() {
    let key = KeyPair::generate_for(&PKCS_ED25519).unwrap();
    let a = Fingerprint::of_cert(&cert_for(&key, "node1")).unwrap();
    let b = Fingerprint::of_cert(&cert_for(&key, "node2")).unwrap();
    assert_eq!(a, b);
    assert!(a.as_ref().starts_with("sha256:") && a.as_ref().len() == 71);

    let one = Identity::generate("node1");
    let two = Identity::generate("node1");
    assert_ne!(one.fingerprint(), two.fingerprint());
    assert_eq!(
        one.fingerprint(),
        Fingerprint::of_cert(&one.cert_der).unwrap()
    );
}

#[test]
fn fingerprint_refuses_a_malformed_value_and_a_non_certificate() {
    assert!(Fingerprint::try_new("sha256:xyz".to_string()).is_err());
    assert!(Fingerprint::try_new(format!("sha256:{}", "A".repeat(64))).is_err());
    assert!(Fingerprint::try_new(format!("sha256:{}", "a".repeat(64))).is_ok());
    assert!(Fingerprint::of_cert(b"not a certificate").is_err());
}

#[test]
fn identity_saves_with_a_0600_key_and_loads_back() {
    let dir = tempdir();
    let id = Identity::generate("node1");
    id.save(&dir, "node").unwrap();
    let mode = std::fs::metadata(dir.join("node.key"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 2, "no temp file left behind: {names:?}");
    let back = Identity::load(&dir, "node").unwrap();
    assert_eq!(back.fingerprint(), id.fingerprint());
    assert_eq!(back.cert_der, id.cert_der);
    assert!(Identity::created_at(&dir, "node") > 0);
    assert_eq!(Identity::created_at(&dir, "absent"), 0);
}

#[test]
fn key_file_readable_by_group_is_refused() {
    let dir = tempdir();
    Identity::generate("node1").save(&dir, "node").unwrap();
    let key = dir.join("node.key");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o640)).unwrap();
    let err = Identity::load(&dir, "node").unwrap_err().to_string();
    assert!(err.contains("chmod 600"), "{err}");
}

#[test]
fn key_that_is_not_the_certificates_is_refused() {
    let dir = tempdir();
    Identity::generate("node1").save(&dir, "node").unwrap();
    Identity::generate("node1").save(&dir, "next").unwrap();
    std::fs::copy(dir.join("next.crt"), dir.join("node.crt")).unwrap();
    let err = Identity::load(&dir, "node").unwrap_err().to_string();
    assert!(err.contains("does not hold the key"), "{err}");
}

#[test]
fn identity_debug_never_prints_the_key() {
    let id = Identity::generate("node1");
    // The exact text: a derived Debug would add the key, in any encoding.
    assert_eq!(
        format!("{id:?}"),
        format!("Identity {{ fingerprint: {:?}, .. }}", id.fingerprint())
    );
}

#[test]
fn a_failed_save_leaves_no_copy_of_the_key() {
    let dir = tempdir();
    // A directory where the certificate's temp file goes makes the save fail
    // after the key's temp file was written.
    std::fs::create_dir(dir.join("node.crt.tmp")).unwrap();
    assert!(Identity::generate("node1").save(&dir, "node").is_err());
    assert!(!dir.join("node.key.tmp").exists());
    assert!(!dir.join("node.key").exists());
}

fn tempdir() -> std::path::PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("fleet-identity-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
