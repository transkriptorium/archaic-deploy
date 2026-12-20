//! The pairing bundle an admin hands to a node operator:
//! `archaic-pair-v1.` + base64url (no padding) of its JSON.

use std::fmt;

use archaic_deploy_core::types::HostName;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::Fingerprint;

pub const PAIRING_TTL_SECS: u64 = 3600;
const PREFIX: &str = "archaic-pair-v1.";

/// A one-time pairing secret: 32 random bytes, base64url without padding.
/// The control stores only its hash.
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn generate() -> Secret {
        let mut bytes = Zeroizing::new([0u8; 32]);
        getrandom::fill(bytes.as_mut()).expect("OS random source");
        Secret(Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.as_ref())))
    }

    /// sha256 of the secret's text form (the 43 base64url characters as
    /// posted), not of the 32 raw bytes. The control must hash with this
    /// function, or check with `matches`, never hash the raw bytes itself.
    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_bytes()).into()
    }

    /// Constant-time check of this secret against a stored hash.
    pub fn matches(&self, hash: &[u8; 32]) -> bool {
        self.hash().ct_eq(hash).into()
    }
}

impl TryFrom<String> for Secret {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Secret, Self::Error> {
        let s = Zeroizing::new(s);
        match URL_SAFE_NO_PAD.decode(s.as_str()).map(Zeroizing::new) {
            Ok(b) if b.len() == 32 => Ok(Secret(s)),
            _ => Err("pairing secret is not 32 bytes of base64url"),
        }
    }
}

impl From<Secret> for String {
    // Serialising copies the text out; that copy is not zeroed.
    fn from(s: Secret) -> String {
        s.0.to_string()
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Secret) -> bool {
        self.0.as_bytes().ct_eq(other.0.as_bytes()).into()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    /// `host:port` of the control's fleet listener.
    pub control: String,
    pub control_fp: Fingerprint,
    pub node: HostName,
    pub secret: Secret,
    pub expires_at: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error("invalid pairing bundle: {0}")]
    Invalid(String),
    #[error("pairing bundle has expired; create a new pairing")]
    Expired,
}

impl Bundle {
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("bundle serialises");
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    /// Checks the format and expiry against the node's clock only. This is a
    /// convenience for the operator, not the security check: the control must
    /// enforce expiry and single use from its own store, by the secret's hash.
    pub fn decode(s: &str, now: u64) -> Result<Bundle, BundleError> {
        let invalid = |m: String| BundleError::Invalid(m);
        let body = s
            .trim()
            .strip_prefix(PREFIX)
            .ok_or_else(|| invalid(format!("does not start with {PREFIX}")))?;
        let json = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|e| invalid(e.to_string()))?;
        let b: Bundle = serde_json::from_slice(&json).map_err(|e| invalid(e.to_string()))?;
        // A bare hostname or IP (IPv6 in brackets): no scheme, path, user or spaces.
        let host_ok = |h: &str| {
            !h.is_empty() && h.bytes().all(|c| c.is_ascii_graphic()) && url::Host::parse(h).is_ok()
        };
        let port_ok = b
            .control
            .rsplit_once(':')
            .is_some_and(|(host, port)| host_ok(host) && port.parse::<u16>().is_ok_and(|p| p > 0));
        if !port_ok {
            return Err(invalid(format!("control {:?} is not host:port", b.control)));
        }
        if now > b.expires_at {
            return Err(BundleError::Expired);
        }
        Ok(b)
    }
}
