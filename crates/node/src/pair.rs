//! `archaic-deploy-node pair <bundle>`: one POST to the control over a TLS
//! connection that pins the control's key. Nothing is written unless the
//! control answers 200.

use std::path::Path;
use std::time::Duration;

use archaic_deploy_fleet::{ALPN_PAIR, Bundle, Identity, PAIR_PATH, Pins, client_config};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::{BodyExt, Limited};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::state::{ControlPin, KEY_STEM, PIN_FILE, private_dir, save_pin};

const PAIR_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ANSWER: usize = 64 * 1024;

#[derive(Deserialize)]
struct Paired {
    fleet: String,
}

pub async fn pair(bundle: &str, dir: &Path, now: u64) -> Result<ControlPin, String> {
    let b = Bundle::decode(bundle, now).map_err(|e| e.to_string())?;
    // Any state of an earlier pairing blocks a new one: its desired set is not this control's.
    if [
        PIN_FILE,
        "node.key",
        "node.crt",
        "next.key",
        crate::DESIRED_FILE,
        crate::drain::FILE,
    ]
    .iter()
    .any(|f| dir.join(f).exists())
    {
        return Err(format!(
            "already paired or state left over ({}): run archaic-deploy-node unpair first",
            dir.display()
        ));
    }
    // In memory until the control says 200.
    let me = Identity::generate(b.node.as_ref());
    let body = serde_json::to_vec(&serde_json::json!({ "secret": b.secret, "node": b.node }))
        .expect("pair body serialises");
    let pins = Pins::new();
    pins.set([b.control_fp.clone()]);
    let tls = client_config(&me, pins, ALPN_PAIR);
    let host = b.control.rsplit_once(':').map_or("", |(h, _)| h);
    let name = rustls::pki_types::ServerName::try_from(
        host.trim_matches(|c| c == '[' || c == ']').to_string(),
    )
    .map_err(|_| format!("bad control address {:?}", b.control))?;

    let ask = async {
        let tcp = TcpStream::connect(&b.control)
            .await
            .map_err(|e| e.to_string())?;
        let tls = TlsConnector::from(tls)
            .connect(name, tcp)
            .await
            .map_err(|e| format!("TLS to the control: {e}"))?;
        if tls.get_ref().1.alpn_protocol() != Some(ALPN_PAIR) {
            return Err("the control did not negotiate the pairing protocol".to_string());
        }
        // Pairing is HTTP/1.1.
        let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|e| e.to_string())?;
        tokio::spawn(conn);
        let req = Request::post(PAIR_PATH)
            .header(header::HOST, &b.control)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .expect("static request");
        let res = send.send_request(req).await.map_err(|e| e.to_string())?;
        if res.status() != StatusCode::OK {
            return Err(format!("the control refused pairing: {}", res.status()));
        }
        let bytes = Limited::new(res.into_body(), MAX_ANSWER)
            .collect()
            .await
            .map_err(|e| format!("pairing answer: {e}"))?
            .to_bytes();
        serde_json::from_slice::<Paired>(&bytes).map_err(|e| format!("pairing answer: {e}"))
    };
    let paired = tokio::time::timeout(PAIR_TIMEOUT, ask)
        .await
        .map_err(|_| "pairing timed out".to_string())??;

    private_dir(dir)?;
    me.save(dir, KEY_STEM).map_err(|e| e.to_string())?;
    let pin = ControlPin {
        control: b.control,
        control_fp: b.control_fp,
        control_next_fp: None,
        node: b.node,
        fleet: paired.fleet,
    };
    save_pin(dir, &pin)?;
    Ok(pin)
}
