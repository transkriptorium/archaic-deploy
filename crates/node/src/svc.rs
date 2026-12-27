//! `/svc/{deployment}/...`: the control reaches a service through the tunnel.
//! The target is never taken from the request: it is `127.0.0.1` and the port
//! of a Ready deployment of this node's Manager whose container carries this
//! node's fleet label, or that container's own address when it is on the
//! network without a way out. Only the path and query are forwarded.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use archaic_deploy_core::{ContainerState, DeploymentName, State};
use axum::body::{Body, HttpBody};
use axum::extract::State as Ax;
use axum::http::header::{CONNECTION, CONTENT_LENGTH, HOST};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use http_body_util::Limited;
use hyper::body::{Frame, SizeHint};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use crate::drain::Call;
use crate::owned::{owned_running, reached_at};
use crate::routes::Fail;
use crate::run::Ctx;

/// RFC 9110 7.6.1, plus `proxy-connection`; a header named by `Connection` goes too.
const HOP: [&str; 9] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn strip_hop(h: &mut HeaderMap) {
    let named: Vec<HeaderName> = h
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|t| HeaderName::from_bytes(t.trim().as_bytes()).ok())
        .collect();
    for n in named {
        h.remove(n);
    }
    for n in HOP {
        h.remove(n);
    }
}

fn fail(s: StatusCode, code: &'static str, why: impl Into<String>) -> Fail {
    Fail(s, code, why.into())
}

/// The deployment name and the path to forward, from the raw request path.
fn split(path: &str) -> Result<(DeploymentName, &str), Fail> {
    let rest = path.strip_prefix("/svc/").unwrap_or_default();
    let (raw, tail) = rest
        .split_once('/')
        .map_or((rest, "/"), |(n, _)| (n, &rest[n.len()..]));
    let name = DeploymentName::try_new(raw).map_err(|_| {
        fail(
            StatusCode::NOT_FOUND,
            "unknown_deployment",
            format!("unknown deployment {raw}"),
        )
    })?;
    let lower = tail.to_ascii_lowercase();
    let tricky = ["%2e", "%2f", "%5c", "%00", "%25"]
        .iter()
        .any(|p| lower.contains(p))
        || tail.contains('\\')
        || tail.split('/').any(|s| s == "." || s == "..");
    if tricky {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "bad_path",
            "dot segments, encoded slashes and backslashes are refused",
        ));
    }
    Ok((name, tail))
}

pub(crate) async fn svc(Ax(ctx): Ax<Arc<Ctx>>, req: Request<Body>) -> Response {
    match forward(&ctx, req).await {
        Ok(r) => r,
        Err(f) => f.into_response(),
    }
}

async fn forward(ctx: &Ctx, req: Request<Body>) -> Result<Response, Fail> {
    let (name, target) = target_of(&req)?;
    let (to, call) = goes_to(ctx, &name).await?;
    proxy(
        to,
        target,
        req,
        ctx.svc_max_body,
        ctx.svc_timeout,
        Some(Box::new(call)),
    )
    .await
}

/// The path and query to forward, and the deployment, of a request to `/svc/...`.
pub(crate) fn target_of(req: &Request<Body>) -> Result<(DeploymentName, String), Fail> {
    let (name, tail) = split(req.uri().path())?;
    let target = match req.uri().query() {
        Some(q) => format!("{tail}?{q}"),
        None => tail.to_string(),
    };
    Ok((name, target))
}

/// Sends `req` to the service at `to` and gives its answer back. Only the method, the path and the query are the request's: the
/// address is never taken from it.
pub(crate) async fn proxy(
    to: SocketAddr,
    target: String,
    req: Request<Body>,
    max: usize,
    timeout: Duration,
    call: Option<Box<dyn Send>>,
) -> Result<Response, Fail> {
    let (mut parts, body) = req.into_parts();
    let declared = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    if declared.is_some_and(|n| n > max) {
        return Err(fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "body too large",
        ));
    }
    strip_hop(&mut parts.headers);
    parts.headers.insert(
        HOST,
        HeaderValue::from_str(&to.to_string()).expect("host is ascii"),
    );
    let mut up = Request::builder()
        .method(parts.method)
        .uri(target)
        .body(Body::new(Limited::new(body, max)))
        .map_err(|e| fail(StatusCode::BAD_REQUEST, "bad_request", e.to_string()))?;
    *up.headers_mut() = parts.headers;

    let head = async {
        let tcp = TcpStream::connect(to).await.map_err(|e| e.to_string())?;
        let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .map_err(|e| e.to_string())?;
        tokio::spawn(conn);
        tx.send_request(up).await.map_err(|e| e.to_string())
    };
    // shortcut: the time bound covers connect to response head; a response body that
    // trickles is bounded by size only, upgrade to a per-frame deadline if one stalls.
    let res = tokio::time::timeout(timeout, head)
        .await
        .map_err(|_| {
            fail(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                "the service did not answer",
            )
        })?
        .map_err(|e| fail(StatusCode::BAD_GATEWAY, "service_error", e))?;
    let (mut rp, rb) = res.into_parts();
    strip_hop(&mut rp.headers);
    let body = Held {
        body: Limited::new(rb, max),
        _call: call,
    };
    Ok(Response::from_parts(rp, Body::new(body)))
}

/// Where a call to `name` goes now, and the call itself, which counts until it is dropped.
async fn goes_to(ctx: &Ctx, name: &DeploymentName) -> Result<(SocketAddr, Call), Fail> {
    // the container that was found can be on its way out by now: then another one has its calls already
    for _ in 0..5 {
        let (st, own) = ctx.node.manager().status_of(name).ok_or_else(|| {
            fail(
                StatusCode::NOT_FOUND,
                "unknown_deployment",
                name.to_string(),
            )
        })?;
        let port = st.url.as_ref().and_then(|u| u.port());
        // The owned, running container that was found ready, published on exactly 127.0.0.1 and this
        // port, is the one address this node may reach. The policy publishes only there,
        // and the IP check also holds for an adopted container no policy started.
        let all = owned_running(ctx.node.host().as_ref(), ctx.node.fleet())
            .await
            .map_err(|e| fail(StatusCode::BAD_GATEWAY, "host_unreachable", e.to_string()))?;
        let mut mine = all
            .iter()
            .filter(|c| c.deployment == *name && c.state == ContainerState::Running);
        let old = ctx.node.drain.old_of(name);
        let found = match st.state == State::Ready {
            true => mine.find(|c| Some(&c.id) == own.as_ref() && c.port == port),
            // an old one that still ends its calls does the work while the new one can't
            false if !st.held => mine.find(|c| old.contains(&c.id)),
            false => None,
        };
        let Some((to, id)) = found.and_then(|c| Some((reached_at(c)?, &c.id))) else {
            // Ready, and its container is not there: it died, or a change went on between the two looks, there and back even. Asleep
            // or loading is the answer at once, unless that has just changed.
            let now = ctx.node.manager().status(name);
            if st.state != State::Ready && now.is_some_and(|n| n.state == st.state) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        };
        if let Some(call) = ctx.node.drain.enter(id) {
            return Ok((to, call));
        }
    }
    Err(fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "not_ready",
        format!("{name} is not ready"),
    ))
}

/// The call goes on until its answer was read or nobody wants it any more.
struct Held<B> {
    body: B,
    _call: Option<Box<dyn Send>>,
}

impl<B: HttpBody + Unpin> HttpBody for Held<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::split;

    #[test]
    fn split_refuses_path_tricks_and_keeps_the_rest() {
        assert_eq!(split("/svc/kraken").unwrap().1, "/");
        assert_eq!(split("/svc/kraken/a/b").unwrap().1, "/a/b");
        assert_eq!(
            split("/svc/kraken//evil.test/x").unwrap().1,
            "//evil.test/x"
        );
        for bad in [
            "/svc/kraken/../x",
            "/svc/kraken/./x",
            "/svc/kraken/%2e%2E/x",
            "/svc/kraken/a%2Fb",
            "/svc/kraken/a%5cb",
            "/svc/kraken/a\\b",
            "/svc/kraken/%252e%252e/x",
        ] {
            assert_eq!(split(bad).unwrap_err().0, 400, "{bad}");
        }
        for bad in ["/svc/../x", "/svc/%2e%2e/x", "/svc//x", "/svc/a:80/x"] {
            assert_eq!(split(bad).unwrap_err().0, 404, "{bad}");
        }
    }
}
