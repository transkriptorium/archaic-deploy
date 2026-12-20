//! One listener, two configs: the ClientHello's ALPN picks pairing or pinned.

use std::sync::Arc;
use std::time::Duration;

use axum::handler::Handler;
use axum::http::StatusCode;
use axum::routing::post;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use rustls::server::Acceptor;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::server::TlsStream;

use crate::Fingerprint;
use crate::pin::{ALPN_PAIR, peer_fingerprint};

pub const PAIR_PATH: &str = "/node/v1/pair";

/// What a listener passes to `accept` unless it has a reason not to.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum Accepted<IO = TcpStream> {
    /// Any key; the stream is not handed out, only `PairingConn::serve`.
    Pairing(PairingConn<IO>),
    /// A key in the pinned set.
    Node(TlsStream<IO>),
}

#[derive(Debug, thiserror::Error)]
pub enum AcceptError {
    #[error("fleet TLS handshake: {0}")]
    Handshake(#[from] std::io::Error),
    #[error("fleet connection took longer than {0:?}")]
    TimedOut(Duration),
    #[error("fleet HTTP: {0}")]
    Http(#[from] hyper::Error),
}

/// `archaic-pair/1` in the ClientHello takes `pairing`; anything else,
/// including no ALPN, takes `pinned`. The whole handshake, client certificate
/// verified, must finish within `timeout`.
pub async fn accept<IO: AsyncRead + AsyncWrite + Unpin>(
    io: IO,
    pinned: Arc<ServerConfig>,
    pairing: Arc<ServerConfig>,
    timeout: Duration,
) -> Result<Accepted<IO>, AcceptError> {
    let handshake = async {
        let start = LazyConfigAcceptor::new(Acceptor::default(), io).await?;
        let wants_pairing = start
            .client_hello()
            .alpn()
            .is_some_and(|mut protos| protos.any(|p| p == ALPN_PAIR));
        Ok(if wants_pairing {
            Accepted::Pairing(PairingConn(start.into_stream(pairing).await?))
        } else {
            Accepted::Node(start.into_stream(pinned).await?)
        })
    };
    tokio::time::timeout(timeout, handshake)
        .await
        .map_err(|_| AcceptError::TimedOut(timeout))?
}

/// A pairing connection: an unpinned key, so it can only ever be served by a
/// router this module builds, holding `POST /node/v1/pair` and nothing else.
#[derive(Debug)]
pub struct PairingConn<IO = TcpStream>(TlsStream<IO>);

impl<IO: AsyncRead + AsyncWrite + Unpin + Send + 'static> PairingConn<IO> {
    /// The key the peer proved it holds; the pair handler records it.
    pub fn fingerprint(&self) -> Option<Fingerprint> {
        peer_fingerprint(self.0.get_ref().1)
    }

    /// Serves HTTP/1.1 until the peer closes or `timeout` has passed, whichever
    /// comes first: `POST /node/v1/pair` reaches `pair`, every other method or
    /// path gets 403. One deadline bounds slow headers, slow bodies and idle
    /// keep-alive alike, since any key can open a pairing connection.
    pub async fn serve<H, T>(self, pair: H, timeout: Duration) -> Result<(), AcceptError>
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        let forbidden = || async { StatusCode::FORBIDDEN };
        let router = axum::Router::new()
            .route(PAIR_PATH, post(pair))
            .method_not_allowed_fallback(forbidden)
            .fallback(forbidden);
        let conn = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(self.0), TowerToHyperService::new(router));
        Ok(tokio::time::timeout(timeout, conn)
            .await
            .map_err(|_| AcceptError::TimedOut(timeout))??)
    }
}
