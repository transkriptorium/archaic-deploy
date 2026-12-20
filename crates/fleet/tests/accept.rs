mod common;

use archaic_deploy_fleet::{
    ALPN_PAIR, AcceptError, Accepted, Fingerprint, Identity, PAIR_PATH, Pins, accept,
    client_config, pairing_server_config, pinned_server_config,
};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::{handshake, loose_client};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

fn pins(fps: impl IntoIterator<Item = Fingerprint>) -> Pins {
    let p = Pins::new();
    p.set(fps);
    p
}

/// A self-signed key outside any `Identity`: (cert der, key der).
fn bare_key() -> (Vec<u8>, Vec<u8>) {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::CertificateParams::new(Vec::<String>::new())
        .unwrap()
        .self_signed(&key)
        .unwrap();
    (cert.der().to_vec(), key.serialize_der())
}

#[tokio::test]
async fn pairing_alpn_takes_an_unknown_key_but_needs_a_certificate() {
    let control = Identity::generate("archaic-control");
    let stranger = Identity::generate("node1");
    let (server, client) = handshake(
        client_config(&stranger, pins([control.fingerprint()]), ALPN_PAIR),
        pinned_server_config(&control, Pins::new()),
        pairing_server_config(&control),
    )
    .await;
    let Ok(Accepted::Pairing(s)) = server else {
        panic!("not a pairing connection: {server:?}")
    };
    assert_eq!(s.fingerprint(), Some(stranger.fingerprint()));
    client.unwrap();

    let (server, _) = handshake(
        loose_client(vec![], None, &[ALPN_PAIR], rustls::DEFAULT_VERSIONS),
        pinned_server_config(&control, Pins::new()),
        pairing_server_config(&control),
    )
    .await;
    assert!(server.is_err(), "pairing without a certificate: {server:?}");
}

#[tokio::test]
async fn no_alpn_gets_the_pinned_config() {
    let control = Identity::generate("archaic-control");
    let (known, known_key) = bare_key();
    let (unknown, unknown_key) = bare_key();
    let pinned = pinned_server_config(&control, pins([Fingerprint::of_cert(&known).unwrap()]));
    let pairing = pairing_server_config(&control);

    let (server, _) = handshake(
        loose_client(
            vec![unknown],
            Some(unknown_key),
            &[],
            rustls::DEFAULT_VERSIONS,
        ),
        pinned.clone(),
        pairing.clone(),
    )
    .await;
    assert!(server.is_err(), "unknown key, no ALPN: {server:?}");

    let (server, _) = handshake(
        loose_client(vec![known], Some(known_key), &[], rustls::DEFAULT_VERSIONS),
        pinned,
        pairing,
    )
    .await;
    assert!(matches!(server, Ok(Accepted::Node(_))), "{server:?}");
}

#[tokio::test]
async fn an_unknown_alpn_is_refused_even_for_a_pinned_key() {
    let control = Identity::generate("archaic-control");
    let (known, known_key) = bare_key();
    let (server, _) = handshake(
        loose_client(
            vec![known.clone()],
            Some(known_key),
            &[b"h2".as_slice()],
            rustls::DEFAULT_VERSIONS,
        ),
        pinned_server_config(&control, pins([Fingerprint::of_cert(&known).unwrap()])),
        pairing_server_config(&control),
    )
    .await;
    assert!(server.is_err(), "{server:?}");
}

#[tokio::test]
async fn a_pairing_connection_reaches_only_post_pair() {
    let control = Identity::generate("archaic-control");
    let stranger = Identity::generate("node1");
    let (server, client) = handshake(
        client_config(&stranger, pins([control.fingerprint()]), ALPN_PAIR),
        pinned_server_config(&control, Pins::new()),
        pairing_server_config(&control),
    )
    .await;
    let Ok(Accepted::Pairing(s)) = server else {
        panic!("{server:?}")
    };
    // The pair handler sees the key the connection proved; nothing else is routable,
    // since serve takes a handler, not a router a caller could add routes to.
    let fp = s.fingerprint().unwrap();
    tokio::spawn(s.serve(move || async move { fp.to_string() }));
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(client.unwrap()))
        .await
        .unwrap();
    tokio::spawn(conn);
    for (method, path, want) in [
        (Method::GET, "/node/v1/connect", StatusCode::FORBIDDEN),
        (Method::POST, "/node/v1/connect", StatusCode::FORBIDDEN),
        (Method::GET, PAIR_PATH, StatusCode::FORBIDDEN),
        (Method::POST, "/node/v1/pair/", StatusCode::FORBIDDEN),
        (Method::POST, "/node/v1/nowhere", StatusCode::FORBIDDEN),
        (Method::POST, PAIR_PATH, StatusCode::OK),
    ] {
        let req = Request::builder()
            .method(method.clone())
            .uri(path)
            .header("host", "control.example")
            .body(Body::empty())
            .unwrap();
        let res = send.send_request(req).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(status, want, "{method} {path}");
        if status == StatusCode::OK {
            assert_eq!(body, stranger.fingerprint().to_string());
        }
    }
}

#[tokio::test]
async fn a_client_that_stalls_mid_handshake_is_dropped_at_the_timeout() {
    let control = Identity::generate("archaic-control");
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    // The first bytes of a TLS record header, then nothing more.
    client.write_all(&[0x16, 0x03, 0x01]).await.unwrap();
    let t = Instant::now();
    let res = accept(
        server,
        pinned_server_config(&control, Pins::new()),
        pairing_server_config(&control),
        Duration::from_millis(200),
    )
    .await;
    assert!(matches!(res, Err(AcceptError::TimedOut(_))), "{res:?}");
    assert!(t.elapsed() < Duration::from_secs(5));
    drop(client);
}
