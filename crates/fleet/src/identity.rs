//! A side's identity is an Ed25519 key in a self-signed certificate; its
//! fingerprint (sha256 of the SubjectPublicKeyInfo) is what the other side pins.

use std::fmt;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use nutype::nutype;
use rcgen::PublicKeyData;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct IdentityError(String);

fn valid_fingerprint(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// `sha256:` + 64 lowercase hex of a certificate's SubjectPublicKeyInfo DER.
#[nutype(validate(predicate = |s| valid_fingerprint(s)), derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Display, AsRef, Serialize, Deserialize))]
pub struct Fingerprint(String);

impl Fingerprint {
    /// Hashes the public key, not the certificate, so a re-issued certificate
    /// for the same key keeps its fingerprint.
    pub fn of_cert(der: &[u8]) -> Result<Fingerprint, IdentityError> {
        let (_, cert) = x509_parser::parse_x509_certificate(der)
            .map_err(|e| IdentityError(format!("not an X.509 certificate: {e}")))?;
        Ok(Self::of_spki(cert.tbs_certificate.subject_pki.raw))
    }

    fn of_spki(spki: &[u8]) -> Fingerprint {
        let hex = format!("sha256:{:x}", Sha256::digest(spki));
        Fingerprint::try_new(hex).expect("sha256 hex is a valid fingerprint")
    }
}

pub struct Identity {
    pub cert_der: Vec<u8>,
    key_der: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

fn io(p: &Path, e: std::io::Error) -> IdentityError {
    IdentityError(format!("{}: {e}", p.display()))
}

fn paths(dir: &Path, stem: &str) -> (PathBuf, PathBuf) {
    (
        dir.join(format!("{stem}.crt")),
        dir.join(format!("{stem}.key")),
    )
}

impl Identity {
    /// A new Ed25519 key and a self-signed certificate with CN `cn`. Validity
    /// spans 2000 to 2100 and is never checked: the pin is the trust.
    pub fn generate(cn: &str) -> Identity {
        let key =
            rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("Ed25519 key generation");
        let mut params = rcgen::CertificateParams::default();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(2100, 1, 1);
        let cert = params.self_signed(&key).expect("self-signed certificate");
        Identity {
            cert_der: cert.der().to_vec(),
            key_der: Zeroizing::new(key.serialize_der()),
        }
    }

    /// A copy of the key for rustls, which holds it for the config's life.
    pub(crate) fn key(&self) -> PrivateKeyDer<'static> {
        PrivatePkcs8KeyDer::from(self.key_der.to_vec()).into()
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of_cert(&self.cert_der).expect("own certificate parses")
    }

    /// Reads `<stem>.crt` and `<stem>.key`; refuses a key readable by group or
    /// others, and a key that is not the certificate's.
    pub fn load(dir: &Path, stem: &str) -> Result<Identity, IdentityError> {
        let (crt, key) = paths(dir, stem);
        let mode = std::fs::metadata(&key)
            .map_err(|e| io(&key, e))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(IdentityError(format!(
                "key file {} is readable by group or others (mode {:o}); chmod 600 it",
                key.display(),
                mode & 0o777
            )));
        }
        // The parse error is not passed on: it could quote a line of the key.
        let key_der = match PrivateKeyDer::from_pem_file(&key) {
            Ok(PrivateKeyDer::Pkcs8(k)) => Zeroizing::new(k.secret_pkcs8_der().to_vec()),
            _ => {
                return Err(IdentityError(format!(
                    "{}: not a PKCS#8 PEM private key",
                    key.display()
                )));
            }
        };
        let cert_der = CertificateDer::from_pem_file(&crt)
            .map_err(|e| IdentityError(format!("{}: {e}", crt.display())))?
            .to_vec();
        let id = Identity { cert_der, key_der };
        let pair = rcgen::KeyPair::try_from(&PrivatePkcs8KeyDer::from(id.key_der.as_slice()))
            .map_err(|_| IdentityError(format!("{}: not a usable private key", key.display())))?;
        if Fingerprint::of_spki(&pair.subject_public_key_info())
            != Fingerprint::of_cert(&id.cert_der)?
        {
            return Err(IdentityError(format!(
                "{} does not hold the key of {}",
                key.display(),
                crt.display()
            )));
        }
        Ok(id)
    }

    /// Writes `<stem>.crt` and `<stem>.key`, each to a 0600 temp file moved
    /// into place, so the key is never readable by others and neither file is
    /// ever half written. A crash between the two renames leaves a mismatched
    /// pair, which `load` refuses.
    pub fn save(&self, dir: &Path, stem: &str) -> Result<(), IdentityError> {
        let (crt, key) = paths(dir, stem);
        let key_pem = Zeroizing::new(pem("PRIVATE KEY", &self.key_der));
        let key_tmp = write_temp(dir, &format!("{stem}.key.tmp"), key_pem.as_bytes())?;
        let crt_tmp = dir.join(format!("{stem}.crt.tmp"));
        let moved = write_temp(
            dir,
            &format!("{stem}.crt.tmp"),
            pem("CERTIFICATE", &self.cert_der).as_bytes(),
        )
        .and_then(|_| std::fs::rename(&key_tmp, &key).map_err(|e| io(&key, e)))
        .and_then(|()| std::fs::rename(&crt_tmp, &crt).map_err(|e| io(&crt, e)));
        if moved.is_err() {
            // No stray copy of the key stays on disk after a failed save.
            let _ = std::fs::remove_file(&key_tmp);
            let _ = std::fs::remove_file(&crt_tmp);
        }
        moved
    }

    /// Seconds since the epoch the key file was written; 0 when it is missing,
    /// which reads as "old enough to rotate".
    pub fn created_at(dir: &Path, stem: &str) -> u64 {
        std::fs::metadata(paths(dir, stem).1)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs())
    }
}

fn write_temp(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf, IdentityError> {
    let tmp = dir.join(name);
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| io(&tmp, e))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| io(&tmp, e))?;
    Ok(tmp)
}

fn pem(tag: &str, der: &[u8]) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let body: Vec<&str> = b64
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    format!(
        "-----BEGIN {tag}-----\n{}\n-----END {tag}-----\n",
        body.join("\n")
    )
}
