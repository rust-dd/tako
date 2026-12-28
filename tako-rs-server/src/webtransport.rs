//! W3C WebTransport on the HTTP/3 servers: the CONNECT request passes the router and middleware,
//! and each QUIC connection carries one session while its other requests still reach the router.
//!
//! ```rust,no_run
//! use tako::Method;
//! use tako::router::Router;
//! use tako::webtransport::{WebTransport, WebTransportSession};
//!
//! async fn echo(wt: WebTransport) -> tako::types::Response {
//!   wt.on_session(|session: WebTransportSession| async move {
//!     while let Ok(Some(stream)) = session.accept_bi().await {
//!       tokio::spawn(async move {
//!         let (mut recv, mut send) = tokio::io::split(stream);
//!         let _ = tokio::io::copy(&mut recv, &mut send).await;
//!       });
//!     }
//!   })
//! }
//!
//! fn router() -> Router {
//!   let mut router = Router::new();
//!   router.route(Method::CONNECT, "/echo", echo);
//!   router
//! }
//! ```

use std::future::Future;

use http::StatusCode;
use http::request::Parts;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::FromRequestParts;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

pub(crate) mod capsule;
pub(crate) mod session;
pub(crate) mod upgrade;

pub use capsule::WebTransportClose;
pub use session::WebTransportSession;
use upgrade::SessionHandler;
pub(crate) use upgrade::SessionSlot;

/// Identifies a WebTransport session: the stream ID of its CONNECT request.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SessionId(pub(crate) u64);

impl TryFrom<u64> for SessionId {
  type Error = u64;

  /// Fails, returning the value, above the largest QUIC stream ID.
  fn try_from(id: u64) -> Result<Self, u64> {
    if id > tako_rs_proto::h3::varint::MAX {
      return Err(id);
    }
    Ok(Self(id))
  }
}

impl From<SessionId> for u64 {
  fn from(id: SessionId) -> Self {
    id.0
  }
}

/// Extractor for an HTTP/3 extended CONNECT with `:protocol = webtransport`; any other request is
/// rejected with [`WebTransportRejection`].
pub struct WebTransport {
  slot: SessionSlot,
}

impl WebTransport {
  /// Accepts the session and returns the handler's `200 OK`; `handler` runs once it is sent.
  /// Returning a non-2xx response instead rejects the session.
  pub fn on_session<F, Fut>(self, handler: F) -> Response
  where
    F: FnOnce(WebTransportSession) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
  {
    let handler = SessionHandler::Shared(Box::new(move |session| Box::pin(handler(session))));
    self.slot.fill(handler);
    Response::new(TakoBody::empty())
  }

  /// [`Self::on_session`] for a handler whose future need not be `Send`: it runs on the
  /// thread-per-core worker that serves the connection, and a multi-threaded server answers 500.
  pub fn on_session_local<F, Fut>(self, handler: F) -> Response
  where
    F: FnOnce(WebTransportSession) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + 'static,
  {
    let handler = SessionHandler::Local(Box::new(move |session| Box::pin(handler(session))));
    self.slot.fill(handler);
    Response::new(TakoBody::empty())
  }
}

impl<'a> FromRequestParts<'a> for WebTransport {
  type Error = WebTransportRejection;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(take(&mut parts.extensions))
  }
}

impl<'a> FromRequest<'a> for WebTransport {
  type Error = WebTransportRejection;

  fn from_request(
    req: &'a mut Request,
  ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(take(req.extensions_mut()))
  }
}

fn take(extensions: &mut http::Extensions) -> Result<WebTransport, WebTransportRejection> {
  extensions
    .remove::<SessionSlot>()
    .map(|slot| WebTransport { slot })
    .ok_or(WebTransportRejection)
}

/// Rejection for a request that is not a WebTransport session request: `400 Bad Request`.
#[derive(Debug)]
pub struct WebTransportRejection;

impl WebTransportRejection {
  const MESSAGE: &'static str = "expected a WebTransport session request";
}

impl std::fmt::Display for WebTransportRejection {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(Self::MESSAGE)
  }
}

impl std::error::Error for WebTransportRejection {}

impl Responder for WebTransportRejection {
  fn into_response(self) -> Response {
    let response = (StatusCode::BAD_REQUEST, Self::MESSAGE).into_response();
    tako_rs_core::responder::FrameworkGenerated::mark(response)
  }
}
