//! TLS 1.3 configs that trust a key by its pinned fingerprint, never by a CA.
//!
//! Session resumption is off on both sides and must stay off: a resumed
//! TLS 1.3 session skips the certificate verifier, so a key that was unpaired
//! or rotated out of the pins could reconnect on an old ticket.
//! `a_key_unpinned_later_cannot_resume_its_session` guards this.

use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::NoServerSessionStorage;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, ClientConfig, CommonState, DigitallySignedStruct, DistinguishedName, Error,
    ServerConfig, SignatureScheme,
};

use crate::{Fingerprint, Identity};

pub const ALPN_PAIR: &[u8] = b"archaic-pair/1";
pub const ALPN_NODE: &[u8] = b"archaic-node/1";

/// The fingerprints a side accepts; shared, so a rotation or an unpair takes
/// effect on the next handshake without rebuilding the config.
#[derive(Debug, Clone, Default)]
pub struct Pins(Arc<RwLock<BTreeSet<Fingerprint>>>);

impl Pins {
    pub fn new() -> Pins {
        Pins::default()
    }

    /// Replaces the whole set.
    pub fn set(&self, fps: impl IntoIterator<Item = Fingerprint>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = fps.into_iter().collect();
    }

    pub fn contains(&self, fp: &Fingerprint) -> bool {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(fp)
    }
}

/// The end-entity certificate's key must be pinned (`None` accepts any key,
/// for pairing). Chains, names, CAs and validity dates are ignored; the TLS 1.3
/// signature is always verified, which proves the peer holds the key.
#[derive(Debug)]
struct PinVerifier {
    pins: Option<Pins>,
    algs: WebPkiSupportedAlgorithms,
}

impl PinVerifier {
    fn new(pins: Option<Pins>) -> Arc<PinVerifier> {
        Arc::new(PinVerifier {
            pins,
            algs: aws_lc_rs::default_provider().signature_verification_algorithms,
        })
    }

    fn check(&self, end_entity: &CertificateDer<'_>) -> Result<(), Error> {
        let fp = Fingerprint::of_cert(end_entity)
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?;
        match &self.pins {
            Some(pins) if !pins.contains(&fp) => Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            )),
            _ => Ok(()),
        }
    }

    fn tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }
}

fn no_tls12() -> Error {
    Error::General("TLS 1.2 is not supported".into())
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.check(end_entity)
            .map(|()| ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(no_tls12())
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.tls13(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for PinVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.check(end_entity)
            .map(|()| ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(no_tls12())
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.tls13(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(aws_lc_rs::default_provider())
}

/// The node's side: presents `me`, accepts only a control key in `server_pins`.
pub fn client_config(me: &Identity, server_pins: Pins, alpn: &[u8]) -> Arc<ClientConfig> {
    let mut c = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 is supported")
        .dangerous()
        .with_custom_certificate_verifier(PinVerifier::new(Some(server_pins)))
        .with_client_auth_cert(vec![me.cert_der.clone().into()], me.key())
        .expect("own identity is usable");
    c.alpn_protocols = vec![alpn.to_vec()];
    // A resumed session skips the verifier, so a changed pin would not apply.
    c.resumption = Resumption::disabled();
    Arc::new(c)
}

fn server_config(me: &Identity, verifier: Arc<PinVerifier>, alpn: &[u8]) -> Arc<ServerConfig> {
    let mut c = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 is supported")
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![me.cert_der.clone().into()], me.key())
        .expect("own identity is usable");
    c.alpn_protocols = vec![alpn.to_vec()];
    // No resumption: every connection presents its key against the current pins.
    c.session_storage = Arc::new(NoServerSessionStorage {});
    c.send_tls13_tickets = 0;
    Arc::new(c)
}

/// The control's node listener: a client certificate whose key is in
/// `client_pins` is required, or the handshake fails.
pub fn pinned_server_config(me: &Identity, client_pins: Pins) -> Arc<ServerConfig> {
    server_config(me, PinVerifier::new(Some(client_pins)), ALPN_NODE)
}

/// The control's pairing listener: a client certificate is still required and
/// its signature verified, but any key is taken. `accept` hands such a
/// connection out only as a `PairingConn`, which serves `POST /node/v1/pair`
/// and nothing else.
pub fn pairing_server_config(me: &Identity) -> Arc<ServerConfig> {
    server_config(me, PinVerifier::new(None), ALPN_PAIR)
}

/// The fingerprint of the key the peer proved it holds in this handshake.
pub fn peer_fingerprint(conn: &CommonState) -> Option<Fingerprint> {
    Fingerprint::of_cert(conn.peer_certificates()?.first()?).ok()
}
