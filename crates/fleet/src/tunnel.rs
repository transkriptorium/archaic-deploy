//! The tunnel: the node dials the control over pinned TLS, upgrades
//! `GET /node/v1/connect` from HTTP/1.1, and from then on the roles reverse:
//! the control is the HTTP/2 client, the node the HTTP/2 server.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode, header};
use axum::response::IntoResponse;
use futures_util::Stream;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::client::conn::http2::SendRequest;
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, watch};
use tokio_rustls::TlsConnector;
use tokio_rustls::server::TlsStream;
use tower::ServiceExt;

use crate::wire::NodeEvent;
use crate::{ALPN_NODE, Fingerprint, HANDSHAKE_TIMEOUT, peer_fingerprint};

/// The `Upgrade:` token of `GET /node/v1/connect`.
pub const UPGRADE: &str = "archaic-node/1";
pub const CONNECT_PATH: &str = "/node/v1/connect";

/// How long `NodeConn::send` waits for a response head.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// The only paths the control can reach on a node.
const NODE_API: [&str; 2] = ["/node/v1/", "/svc/"];

/// h2's own default frame size, set explicitly so the bound is visible.
const MAX_FRAME: u32 = 16 * 1024;
const MAX_HEADERS: u32 = 64 * 1024;

/// The tunnel's bounds, the same on both ends.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Concurrent streams the node accepts.
    pub max_streams: u32,
    pub stream_window: u32,
    pub conn_window: u32,
    /// HTTP/2 ping interval, and how long a ping may go unanswered before the
    /// connection is dropped.
    pub ping_every: Duration,
    pub ping_timeout: Duration,
    /// One SSE event, as `sse_events` reads it.
    pub max_event_bytes: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_streams: 256,
            stream_window: 1 << 20,
            conn_window: 16 << 20,
            ping_every: Duration::from_secs(10),
            ping_timeout: Duration::from_secs(20),
            max_event_bytes: 1 << 20,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TunnelError {
    #[error("tunnel I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("tunnel HTTP: {0}")]
    Http(#[from] hyper::Error),
    #[error("bad control address {0:?}")]
    BadAddr(String),
    #[error("the connection did not negotiate {UPGRADE}")]
    NotNodeAlpn,
    #[error("the upgrade was refused: {0}")]
    Refused(StatusCode),
    #[error("the connection ended without an upgrade")]
    NoUpgrade,
    #[error("no answer within {0:?}")]
    TimedOut(Duration),
    #[error("the tunnel ended: {0}")]
    Ended(String),
    #[error("an SSE event over {0} bytes")]
    EventTooLarge(usize),
    #[error("bad SSE event: {0}")]
    BadEvent(String),
}

/// Which side ended a tunnel, and why, as far as this side can tell: hyper alone says "connection error".
fn why_ended(r: &Result<(), hyper::Error>) -> String {
    let Err(e) = r else {
        return "the other side closed it".into();
    };
    if e.is_timeout() {
        return "this side closed it, as the other one did not answer its pings".into();
    }
    let mut why = format!("the connection broke: {e}");
    let mut cause = std::error::Error::source(e);
    while let Some(c) = cause {
        why += &format!(": {c}");
        cause = c.source();
    }
    why
}

impl TunnelError {
    /// Somebody answered and ended the connection without a tunnel, as a control does with a key that it does not know. It gives no
    /// reason, so it can also be another program at that address.
    pub fn turned_away(&self) -> bool {
        use std::io::ErrorKind::*;
        match self {
            Self::Io(e) => matches!(
                e.kind(),
                InvalidData | UnexpectedEof | ConnectionReset | BrokenPipe
            ),
            Self::Http(_) | Self::Refused(_) | Self::NoUpgrade => true,
            _ => false,
        }
    }
}

/// The node's end of the tunnel: serves the node API until the connection
/// ends. Dropping it closes the connection.
pub struct Served(
    Pin<Box<dyn Future<Output = Result<(), hyper::Error>> + Send>>,
    Fingerprint,
);

impl Served {
    /// The key the control proved it holds in this handshake.
    pub fn control_fp(&self) -> &Fingerprint {
        &self.1
    }
}

impl Future for Served {
    /// Why it ended.
    type Output = String;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.as_mut().poll(cx).map(|r| why_ended(&r))
    }
}

/// Node side: TLS to `addr` with `tls` (which must offer `ALPN_NODE` and pin
/// the control), the upgrade, then `svc` served as the HTTP/2 server. The node
/// sends no name: the control knows it by its key.
pub async fn dial(
    addr: &str,
    tls: Arc<ClientConfig>,
    svc: axum::Router,
    l: &Limits,
) -> Result<Served, TunnelError> {
    let host = addr
        .rsplit_once(':')
        .map(|(h, _)| h.trim_start_matches('[').trim_end_matches(']'))
        .ok_or_else(|| TunnelError::BadAddr(addr.into()))?;
    let name =
        ServerName::try_from(host.to_string()).map_err(|_| TunnelError::BadAddr(addr.into()))?;
    let upgrade = async {
        let tcp = TcpStream::connect(addr).await?;
        let tls = TlsConnector::from(tls).connect(name, tcp).await?;
        if tls.get_ref().1.alpn_protocol() != Some(ALPN_NODE) {
            return Err(TunnelError::NotNodeAlpn);
        }
        // The pinned client config always has a verified server certificate here.
        let fp = peer_fingerprint(tls.get_ref().1).ok_or(TunnelError::NotNodeAlpn)?;
        let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
        // Ends once the IO is handed to the upgrade, or when `send` is dropped.
        tokio::spawn(conn.with_upgrades());
        let req = Request::get(CONNECT_PATH)
            .header(header::HOST, addr)
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, UPGRADE)
            .body(Body::empty())
            .expect("static request");
        let res = send.send_request(req).await?;
        if res.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(TunnelError::Refused(res.status()));
        }
        Ok((hyper::upgrade::on(res).await?, fp))
    };
    let (io, fp) = tokio::time::timeout(HANDSHAKE_TIMEOUT, upgrade)
        .await
        .map_err(|_| TunnelError::TimedOut(HANDSHAKE_TIMEOUT))??;

    let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
        let svc = svc.clone();
        async move {
            let path = req.uri().path();
            if NODE_API.iter().any(|p| path.starts_with(p)) {
                svc.oneshot(req).await
            } else {
                Ok::<_, Infallible>(StatusCode::NOT_FOUND.into_response())
            }
        }
    });
    let conn = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .max_concurrent_streams(l.max_streams)
        .initial_stream_window_size(l.stream_window)
        .initial_connection_window_size(l.conn_window)
        .max_frame_size(MAX_FRAME)
        .max_header_list_size(MAX_HEADERS)
        .keep_alive_interval(l.ping_every)
        .keep_alive_timeout(l.ping_timeout)
        .serve_connection(io, svc);
    Ok(Served(Box::pin(conn), fp))
}

fn status(s: StatusCode) -> Response<Body> {
    s.into_response()
}

/// Control side, on a connection `accept` returned as `Accepted::Node`: serves
/// HTTP/1.1 with one route, `GET /node/v1/connect` with `Upgrade:
/// archaic-node/1`; everything else gets 403 (426 for the connect path without
/// the upgrade). Returns the node's proven key and the tunnel, or an error if
/// no upgrade happened within `timeout`.
pub async fn serve_node<IO>(
    tls: TlsStream<IO>,
    l: &Limits,
    timeout: Duration,
) -> Result<(Fingerprint, NodeConn), TunnelError>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let session = tls.get_ref().1;
    if session.alpn_protocol() != Some(ALPN_NODE) {
        return Err(TunnelError::NotNodeAlpn);
    }
    // The pinned config always has a verified client certificate here.
    let fp = peer_fingerprint(session).ok_or(TunnelError::NotNodeAlpn)?;

    let (tx, rx) = oneshot::channel::<OnUpgrade>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let svc = hyper::service::service_fn(move |mut req: Request<Incoming>| {
        let tx = tx.clone();
        async move {
            if req.method() != Method::GET || req.uri().path() != CONNECT_PATH {
                return Ok::<_, Infallible>(status(StatusCode::FORBIDDEN));
            }
            let wants = req
                .headers()
                .get(header::UPGRADE)
                .is_some_and(|v| v.as_bytes() == UPGRADE.as_bytes());
            if !wants {
                let mut r = status(StatusCode::UPGRADE_REQUIRED);
                r.headers_mut()
                    .insert(header::UPGRADE, header::HeaderValue::from_static(UPGRADE));
                return Ok(r);
            }
            let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                return Ok(status(StatusCode::CONFLICT));
            };
            let _ = tx.send(hyper::upgrade::on(&mut req));
            let mut r = status(StatusCode::SWITCHING_PROTOCOLS);
            r.headers_mut().insert(
                header::CONNECTION,
                header::HeaderValue::from_static("upgrade"),
            );
            r.headers_mut()
                .insert(header::UPGRADE, header::HeaderValue::from_static(UPGRADE));
            Ok(r)
        }
    });
    let conn = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(tls), svc)
        .with_upgrades();
    // One deadline over the whole HTTP/1.1 phase: slow headers, slow bodies and
    // idle keep-alive all end here.
    let upgraded = tokio::time::timeout(timeout, async {
        conn.await?;
        let on = rx.await.map_err(|_| TunnelError::NoUpgrade)?;
        Ok::<_, TunnelError>(on.await?)
    })
    .await
    .map_err(|_| TunnelError::TimedOut(timeout))??;
    Ok((fp, accept_upgraded(upgraded, l).await?))
}

/// Control side: the HTTP/2 client over an upgraded node connection. Only
/// `serve_node` calls it: the upgraded IO carries no pin evidence of its own.
pub(crate) async fn accept_upgraded(io: Upgraded, l: &Limits) -> Result<NodeConn, TunnelError> {
    let (send, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .initial_max_send_streams(l.max_streams as usize)
        .initial_stream_window_size(l.stream_window)
        .initial_connection_window_size(l.conn_window)
        .max_frame_size(MAX_FRAME)
        .max_header_list_size(MAX_HEADERS)
        .keep_alive_interval(l.ping_every)
        .keep_alive_timeout(l.ping_timeout)
        .keep_alive_while_idle(true)
        .handshake(io)
        .await?;
    let (done, closed) = watch::channel(None);
    tokio::spawn(async move {
        let why = why_ended(&conn.await);
        let _ = done.send(Some(why));
    });
    Ok(NodeConn { send, closed })
}

/// The control's handle on one node's tunnel; clones share the connection.
#[derive(Debug, Clone)]
pub struct NodeConn {
    send: SendRequest<Body>,
    /// Why it ended, once it has.
    closed: watch::Receiver<Option<String>>,
}

impl NodeConn {
    /// `send_within` with `SEND_TIMEOUT`.
    pub async fn send(&self, req: Request<Body>) -> Result<Response<Incoming>, TunnelError> {
        self.send_within(req, SEND_TIMEOUT).await
    }

    /// Sends `req` and waits for the response head for at most `timeout`. Pings
    /// keep a node that never answers alive, so without this a caller waits
    /// forever. The body is not covered: the caller bounds it.
    pub async fn send_within(
        &self,
        mut req: Request<Body>,
        timeout: Duration,
    ) -> Result<Response<Incoming>, TunnelError> {
        // so that the node knows what this side can read
        let version = HeaderValue::from_static(env!("CARGO_PKG_VERSION"));
        req.headers_mut()
            .entry(archaic_deploy_core::VERSION_HEADER)
            .or_insert(version);
        let mut send = self.send.clone();
        let head = async {
            send.ready().await?;
            send.send_request(req).await
        };
        match tokio::time::timeout(timeout, head).await {
            Ok(Ok(res)) => Ok(res),
            // the end of the tunnel is known a moment after the call that it broke
            Ok(Err(e)) => {
                let ended = tokio::time::timeout(Duration::from_millis(200), self.closed()).await;
                Err(ended.map_or(e.into(), TunnelError::Ended))
            }
            Err(_) => Err(TunnelError::TimedOut(timeout)),
        }
    }

    /// Resolves once the connection has ended, and says why.
    pub async fn closed(&self) -> String {
        let mut c = self.closed.clone();
        let why = c.wait_for(Option::is_some).await;
        why.ok().and_then(|w| w.clone()).unwrap_or_default()
    }
}

/// Reads `GET /node/v1/events` as `NodeEvent`s. An event over
/// `max_event_bytes`, or one that does not parse, ends the stream with an error.
pub fn sse_events(
    body: Incoming,
    max_event_bytes: usize,
) -> impl Stream<Item = Result<NodeEvent, TunnelError>> + Send {
    struct S {
        body: Incoming,
        buf: Vec<u8>,
        done: bool,
    }
    let s = S {
        body,
        buf: vec![],
        done: false,
    };
    futures_util::stream::unfold(s, move |mut s| async move {
        loop {
            if s.done {
                return None;
            }
            if let Some((end, next)) = block_end(&s.buf) {
                let block: Vec<u8> = s.buf.drain(..next).take(end).collect();
                if block.len() > max_event_bytes {
                    s.done = true;
                    return Some((Err(TunnelError::EventTooLarge(max_event_bytes)), s));
                }
                match parse_block(&block) {
                    Ok(None) => continue,
                    Ok(Some(ev)) => return Some((Ok(ev), s)),
                    Err(e) => {
                        s.done = true;
                        return Some((Err(e), s));
                    }
                }
            }
            if s.buf.len() > max_event_bytes {
                s.done = true;
                return Some((Err(TunnelError::EventTooLarge(max_event_bytes)), s));
            }
            match s.body.frame().await {
                None => return None,
                Some(Err(e)) => {
                    s.done = true;
                    return Some((Err(e.into()), s));
                }
                Some(Ok(f)) => {
                    if let Ok(data) = f.into_data() {
                        s.buf.extend_from_slice(&data);
                    }
                }
            }
        }
    })
}

/// The end of the first event block (up to its blank line) and where the next
/// one starts. shortcut: lines end in `\n` or `\r\n`, not a lone `\r`; enough
/// for axum's and our own SSE, extend if another producer appears.
fn block_end(buf: &[u8]) -> Option<(usize, usize)> {
    (0..buf.len()).find_map(|i| {
        let rest = &buf[i..];
        if rest.starts_with(b"\n\n") {
            Some((i, i + 2))
        } else if rest.starts_with(b"\n\r\n") {
            Some((i, i + 3))
        } else {
            None
        }
    })
}

/// One block's `event:` and `data:` lines; a block with no data (a keep-alive
/// comment) is no event.
fn parse_block(block: &[u8]) -> Result<Option<NodeEvent>, TunnelError> {
    let text = std::str::from_utf8(block).map_err(|e| TunnelError::BadEvent(e.to_string()))?;
    let (mut name, mut data) = ("message", None::<String>);
    for line in text.split('\n').map(|l| l.trim_end_matches('\r')) {
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => name = value,
            "data" => match &mut data {
                Some(d) => {
                    d.push('\n');
                    d.push_str(value);
                }
                None => data = Some(value.to_string()),
            },
            _ => {}
        }
    }
    let Some(data) = data else { return Ok(None) };
    NodeEvent::parse(name, &data)
        .map(Some)
        .map_err(|e| TunnelError::BadEvent(format!("{name}: {e}")))
}
