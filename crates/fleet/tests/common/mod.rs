#![allow(dead_code)]
//! Real rustls handshakes over an in-memory duplex pipe.

use std::sync::Arc;

use archaic_deploy_fleet::{AcceptError, Accepted, HANDSHAKE_TIMEOUT, accept};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use tokio::io::DuplexStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

pub type ClientSide = Result<TlsStream<DuplexStream>, std::io::Error>;
pub type ServerSide = Result<Accepted<DuplexStream>, AcceptError>;

pub async fn handshake(
    client: Arc<ClientConfig>,
    pinned: Arc<ServerConfig>,
    pairing: Arc<ServerConfig>,
) -> (ServerSide, ClientSide) {
    let (c, s) = tokio::io::duplex(64 * 1024);
    let name = ServerName::try_from("control.example").unwrap();
    tokio::join!(
        accept(s, pinned, pairing, HANDSHAKE_TIMEOUT),
        TlsConnector::from(client).connect(name, c)
    )
}

/// A test client that trusts any server, for clients our `client_config`
/// cannot build: no certificate, a CA chain, TLS 1.2.
#[derive(Debug)]
struct AnyServer;

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// `chain` empty means no client certificate.
pub fn loose_client(
    chain: Vec<Vec<u8>>,
    key: Option<Vec<u8>>,
    alpn: &[&[u8]],
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> Arc<ClientConfig> {
    let b = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(versions)
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AnyServer));
    let mut c = match key {
        None => b.with_no_client_auth(),
        Some(k) => b
            .with_client_auth_cert(
                chain.into_iter().map(CertificateDer::from).collect(),
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(k)),
            )
            .unwrap(),
    };
    c.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
    Arc::new(c)
}

/// A CA and a leaf it signed: (leaf der, leaf key der, ca der).
pub fn ca_signed_leaf() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, PKCS_ED25519};
    let ca_key = KeyPair::generate_for(&PKCS_ED25519).unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca, &ca_key);
    let leaf_key = KeyPair::generate_for(&PKCS_ED25519).unwrap();
    let leaf = CertificateParams::new(vec!["control.example".to_string()])
        .unwrap()
        .signed_by(&leaf_key, &issuer)
        .unwrap();
    (
        leaf.der().to_vec(),
        leaf_key.serialize_der(),
        ca_cert.der().to_vec(),
    )
}

/// Presents `cert` but signs with `key`, as a thief holding only a copied
/// certificate would. `with_client_auth_cert` refuses this pair, a resolver does not.
#[derive(Debug)]
struct Mismatched(Arc<rustls::sign::CertifiedKey>);

impl rustls::client::ResolvesClientCert for Mismatched {
    fn resolve(
        &self,
        _: &[&[u8]],
        _: &[SignatureScheme],
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
    fn has_certs(&self) -> bool {
        true
    }
}

pub fn client_with_stolen_cert(cert: Vec<u8>, key: Vec<u8>, alpn: &[u8]) -> Arc<ClientConfig> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let signer = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
        .unwrap();
    let ck = rustls::sign::CertifiedKey::new(vec![CertificateDer::from(cert)], signer);
    let mut c = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServer))
        .with_client_cert_resolver(Arc::new(Mismatched(Arc::new(ck))));
    c.alpn_protocols = vec![alpn.to_vec()];
    Arc::new(c)
}

/// The rustls error under a failed handshake's I/O error.
pub fn tls_error(e: &std::io::Error) -> rustls::Error {
    e.get_ref()
        .and_then(|i| i.downcast_ref::<rustls::Error>())
        .cloned()
        .unwrap_or_else(|| panic!("not a TLS error: {e:?}"))
}

/// Why the server side refused the handshake.
pub fn server_refusal(s: ServerSide) -> rustls::Error {
    match s {
        Err(AcceptError::Handshake(e)) => tls_error(&e),
        other => panic!("not a handshake refusal: {other:?}"),
    }
}

/// Why the client side refused the handshake.
pub fn client_refusal(c: ClientSide) -> rustls::Error {
    tls_error(&c.expect_err("the client accepted"))
}
