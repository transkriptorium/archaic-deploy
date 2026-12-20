//! One listener, two configs: the ClientHello's ALPN picks pairing or pinned.

use std::sync::Arc;

use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rustls::ServerConfig;
use rustls::server::Acceptor;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::server::TlsStream;

use crate::pin::ALPN_PAIR;

pub const PAIR_PATH: &str = "/node/v1/pair";

#[derive(Debug)]
pub enum Accepted<IO = TcpStream> {
    /// Any key; serve it only through `pairing_only`.
    Pairing(TlsStream<IO>),
    /// A key in the pinned set.
    Node(TlsStream<IO>),
}

#[derive(Debug, thiserror::Error)]
#[error("fleet TLS handshake: {0}")]
pub struct AcceptError(#[from] std::io::Error);

/// `archaic-pair/1` in the ClientHello takes `pairing`; anything else,
/// including no ALPN, takes `pinned`. The handshake is complete, client
/// certificate verified, when this returns. The caller bounds its duration.
pub async fn accept<IO: AsyncRead + AsyncWrite + Unpin>(
    io: IO,
    pinned: Arc<ServerConfig>,
    pairing: Arc<ServerConfig>,
) -> Result<Accepted<IO>, AcceptError> {
    let start = LazyConfigAcceptor::new(Acceptor::default(), io).await?;
    let wants_pairing = start
        .client_hello()
        .alpn()
        .is_some_and(|mut protos| protos.any(|p| p == ALPN_PAIR));
    Ok(if wants_pairing {
        Accepted::Pairing(start.into_stream(pairing).await?)
    } else {
        Accepted::Node(start.into_stream(pinned).await?)
    })
}

/// What a pairing connection serves: `POST /node/v1/pair` reaches `router`,
/// every other method and path is 403 before routing. Apply it last, to the
/// finished router.
pub fn pairing_only(router: axum::Router) -> axum::Router {
    router.layer(axum::middleware::from_fn(
        |req: Request, next: Next| async move {
            if req.method() == Method::POST && req.uri().path() == PAIR_PATH {
                next.run(req).await
            } else {
                Response::from(StatusCode::FORBIDDEN.into_response())
            }
        },
    ))
}
