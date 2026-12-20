mod common;

use archaic_deploy_fleet::{
    ALPN_NODE, ALPN_PAIR, Accepted, Fingerprint, Identity, Pins, client_config,
    pairing_server_config, peer_fingerprint, pinned_server_config,
};
use common::{ca_signed_leaf, client_refusal, handshake, loose_client, server_refusal};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{CertificateError, Error as TlsError};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn unpinned() -> TlsError {
    TlsError::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
}

fn pins(ids: &[&Identity]) -> Pins {
    let p = Pins::new();
    p.set(ids.iter().map(|i| i.fingerprint()));
    p
}

#[tokio::test]
async fn pinned_pair_handshakes() {
    let control = Identity::generate("archaic-control");
    let node = Identity::generate("node1");
    let (server, client) = handshake(
        client_config(&node, pins(&[&control]), ALPN_NODE),
        pinned_server_config(&control, pins(&[&node])),
        pairing_server_config(&control),
    )
    .await;
    let Ok(Accepted::Node(s)) = server else {
        panic!("not a node connection: {server:?}")
    };
    assert_eq!(peer_fingerprint(s.get_ref().1), Some(node.fingerprint()));
    assert_eq!(s.get_ref().1.alpn_protocol(), Some(ALPN_NODE));
    let c = client.unwrap();
    assert_eq!(peer_fingerprint(c.get_ref().1), Some(control.fingerprint()));
}

#[tokio::test]
async fn client_refuses_a_server_key_it_did_not_pin() {
    let control = Identity::generate("archaic-control");
    let other = Identity::generate("archaic-control");
    let node = Identity::generate("node1");
    for alpn in [ALPN_NODE, ALPN_PAIR] {
        let (_, client) = handshake(
            client_config(&node, pins(&[&other]), alpn),
            pinned_server_config(&control, pins(&[&node])),
            pairing_server_config(&control),
        )
        .await;
        assert_eq!(client_refusal(client), unpinned());
    }
}

#[tokio::test]
async fn pinned_config_refuses_an_unknown_client_in_the_handshake() {
    let control = Identity::generate("archaic-control");
    let node = Identity::generate("node1");
    let stranger = Identity::generate("node1");
    let (server, _) = handshake(
        client_config(&stranger, pins(&[&control]), ALPN_NODE),
        pinned_server_config(&control, pins(&[&node])),
        pairing_server_config(&control),
    )
    .await;
    assert_eq!(server_refusal(server), unpinned());
}

#[tokio::test]
async fn a_normal_connection_without_a_client_certificate_is_refused() {
    let control = Identity::generate("archaic-control");
    let node = Identity::generate("node1");
    let (server, _) = handshake(
        loose_client(vec![], None, &[ALPN_NODE], rustls::DEFAULT_VERSIONS),
        pinned_server_config(&control, pins(&[&node])),
        pairing_server_config(&control),
    )
    .await;
    assert_eq!(server_refusal(server), TlsError::NoCertificatesPresented);
}

#[tokio::test]
async fn either_of_two_pins_is_accepted_during_rotation() {
    let control = Identity::generate("archaic-control");
    let current = Identity::generate("node1");
    let next = Identity::generate("node1");
    let client_pins = pins(&[&control]);
    let server_pins = pins(&[&current, &next]);
    let pinned = pinned_server_config(&control, server_pins.clone());
    let pairing = pairing_server_config(&control);
    for id in [&current, &next] {
        let (server, _) = handshake(
            client_config(id, client_pins.clone(), ALPN_NODE),
            pinned.clone(),
            pairing.clone(),
        )
        .await;
        assert!(matches!(server, Ok(Accepted::Node(_))), "{server:?}");
    }
    server_pins.set([next.fingerprint()]);
    assert!(server_pins.contains(&next.fingerprint()));
    assert!(!server_pins.contains(&current.fingerprint()));
    let (server, _) = handshake(
        client_config(&current, client_pins, ALPN_NODE),
        pinned,
        pairing,
    )
    .await;
    assert_eq!(server_refusal(server), unpinned(), "retired key");
}

#[tokio::test]
async fn a_key_unpinned_later_cannot_resume_its_session() {
    let control = Identity::generate("archaic-control");
    let node = Identity::generate("node1");
    let server_pins = pins(&[&node]);
    let client = client_config(&node, pins(&[&control]), ALPN_NODE);
    let pinned = pinned_server_config(&control, server_pins.clone());
    let pairing = pairing_server_config(&control);
    let (server, client_side) = handshake(client.clone(), pinned.clone(), pairing.clone()).await;
    let Ok(Accepted::Node(mut s)) = server else {
        panic!("{server:?}")
    };
    // Reading after the handshake is what takes in any session tickets.
    s.write_all(b"x").await.unwrap();
    s.flush().await.unwrap();
    let mut byte = [0u8; 1];
    client_side.unwrap().read_exact(&mut byte).await.unwrap();
    server_pins.set([]);
    let (server, _) = handshake(client, pinned, pairing).await;
    assert_eq!(server_refusal(server), unpinned(), "resumed past the pin");
}

#[tokio::test]
async fn tls12_is_refused() {
    let control = Identity::generate("archaic-control");
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::CertificateParams::new(Vec::<String>::new())
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let pinned = Pins::new();
    pinned.set([Fingerprint::of_cert(cert.der()).unwrap()]);
    let (server, _) = handshake(
        loose_client(
            vec![cert.der().to_vec()],
            Some(key.serialize_der()),
            &[ALPN_NODE],
            &[&rustls::version::TLS12],
        ),
        pinned_server_config(&control, pinned),
        pairing_server_config(&control),
    )
    .await;
    assert_eq!(
        server_refusal(server),
        TlsError::PeerIncompatible(rustls::PeerIncompatible::Tls12NotOfferedOrEnabled)
    );
}

#[tokio::test]
async fn a_ca_signed_cert_with_the_wrong_key_is_refused() {
    let control = Identity::generate("archaic-control");
    let (leaf, leaf_key, ca) = ca_signed_leaf();
    let ca_pin = Pins::new();
    ca_pin.set([Fingerprint::of_cert(&ca).unwrap()]);

    // A node presenting a leaf whose issuer is pinned: the leaf's own key is not.
    let (server, _) = handshake(
        loose_client(
            vec![leaf.clone(), ca.clone()],
            Some(leaf_key.clone()),
            &[ALPN_NODE],
            rustls::DEFAULT_VERSIONS,
        ),
        pinned_server_config(&control, ca_pin.clone()),
        pairing_server_config(&control),
    )
    .await;
    assert_eq!(server_refusal(server), unpinned());

    // A control presenting a CA-signed chain to a node that pinned the CA.
    let node = Identity::generate("node1");
    let mut impostor = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(leaf), CertificateDer::from(ca)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key)),
        )
        .unwrap();
    impostor.alpn_protocols = vec![ALPN_NODE.to_vec()];
    let (_, client) = handshake(
        client_config(&node, ca_pin, ALPN_NODE),
        Arc::new(impostor),
        pairing_server_config(&control),
    )
    .await;
    assert_eq!(client_refusal(client), unpinned(), "CA-signed control");
}

#[tokio::test]
async fn a_pinned_certificate_without_its_key_is_refused() {
    let control = Identity::generate("archaic-control");
    let node = Identity::generate("node1");
    let thief_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    for alpn in [ALPN_NODE, ALPN_PAIR] {
        let (server, _) = handshake(
            common::client_with_stolen_cert(node.cert_der.clone(), thief_key.serialize_der(), alpn),
            pinned_server_config(&control, pins(&[&node])),
            pairing_server_config(&control),
        )
        .await;
        assert_eq!(
            server_refusal(server),
            TlsError::InvalidCertificate(CertificateError::BadSignature),
            "{}",
            String::from_utf8_lossy(alpn)
        );
    }
}
