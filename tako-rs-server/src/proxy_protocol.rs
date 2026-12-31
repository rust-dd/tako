//! PROXY protocol v1 (text) and v2 (binary) parsing, for the real client address a load balancer
//! such as `HAProxy` or AWS NLB prepends to each TCP connection.
//!
//! # Examples
//!
//! ## With a raw TCP listener
//! ```rust,no_run
//! # fn example() -> Result<(), tako::ServerError> {
//! use tako::Backend;
//! use tako::Server;
//! use tako::proxy_protocol::read_proxy_protocol;
//! use tako::router::Router;
//! use tako::server::Tcp;
//!
//! Server::builder()
//!   .thread_per_core(Backend::Tokio)
//!   .listen(
//!     Tcp(|mut stream, _peer| async move {
//!       let header = read_proxy_protocol(&mut stream).await?;
//!       println!("Real client: {:?}", header.source);
//!       // Continue reading HTTP or custom protocol data from stream...
//!       Ok(())
//!     }),
//!     "0.0.0.0:8080",
//!   )
//!   .serve(Router::new())
//! # }
//! ```
//!
//! ## HTTP server with PROXY protocol
//! ```rust,no_run
//! # fn example() -> Result<(), tako::ServerError> {
//! use tako::Backend;
//! use tako::Server;
//! use tako::router::Router;
//! use tako::server::{Http1, Proxy};
//!
//! Server::builder()
//!   .thread_per_core(Backend::Tokio)
//!   .listen(Proxy(Http1), "0.0.0.0:8080")
//!   .serve(Router::new())
//! # }
//! ```

use std::io;
use std::net::SocketAddr;
use std::ops::ControlFlow;

use http::HeaderValue;
use http::header::FORWARDED;
use tako_rs_core::server_support::annotate;
use tako_rs_proto::proxy::Parsed;
pub use tako_rs_proto::proxy::ProxyFields;
pub use tako_rs_proto::proxy::ProxyHeader;
pub use tako_rs_proto::proxy::ProxyTlsInfo;
pub use tako_rs_proto::proxy::ProxyTlv;
pub use tako_rs_proto::proxy::ProxyTransport;
pub use tako_rs_proto::proxy::ProxyVersion;

/// Room for a v2 header with the longest addresses, those of Unix sockets, and for any v1 header.
const USUAL: usize = 232;

/// Reads a v1 or v2 header and leaves the stream at the first byte after it; an unrecognized or
/// malformed header is an `InvalidData` error.
pub async fn read_proxy_protocol<R: tokio::io::AsyncReadExt + Unpin>(
  reader: &mut R,
) -> io::Result<ProxyHeader> {
  let mut buf = Vec::with_capacity(USUAL);
  loop {
    let needed = match next(&buf)? {
      ControlFlow::Break(header) => return Ok(header),
      ControlFlow::Continue(needed) => needed,
    };
    let start = buf.len();
    buf.resize(start + needed, 0);
    let read = reader.read(&mut buf[start..]).await?;
    buf.truncate(start + read);
    if read == 0 {
      return Err(io::ErrorKind::UnexpectedEof.into());
    }
  }
}

/// [`read_proxy_protocol`] for a compio stream, such as one a `Tcp` handler gets on
/// `Backend::Compio`.
#[cfg(feature = "compio")]
pub async fn read_proxy_protocol_compio<R: compio::io::AsyncRead>(
  reader: &mut R,
) -> io::Result<ProxyHeader> {
  use compio::buf::IntoInner;
  use compio::buf::IoBuf;

  let mut buf = Vec::with_capacity(USUAL);
  loop {
    let needed = match next(&buf)? {
      ControlFlow::Break(header) => return Ok(header),
      ControlFlow::Continue(needed) => needed,
    };
    let start = buf.len();
    buf.reserve(needed);
    let compio::BufResult(read, slice) = reader.read(buf.slice(start..start + needed)).await;
    buf = slice.into_inner();
    if read? == 0 {
      return Err(io::ErrorKind::UnexpectedEof.into());
    }
  }
}

/// Parses the bytes read so far: the header, or how many more bytes to read without passing it.
fn next(buf: &[u8]) -> io::Result<ControlFlow<ProxyHeader, usize>> {
  match tako_rs_proto::proxy::parse(buf) {
    Parsed::Incomplete { needed } => Ok(ControlFlow::Continue(needed)),
    Parsed::Header(header, consumed) => {
      debug_assert_eq!(consumed, buf.len(), "reads never pass the parser's hint");
      Ok(ControlFlow::Break(header))
    }
    Parsed::Invalid(err) => Err(io::Error::new(io::ErrorKind::InvalidData, err)),
  }
}

/// What a PROXY header changes in each request of its connection.
pub(crate) struct Forwarding {
  header: ProxyHeader,
  forwarded: Option<HeaderValue>,
}

impl Forwarding {
  pub(crate) fn new(header: ProxyHeader) -> Self {
    let forwarded = header.source.and_then(|source| {
      let value = match source {
        SocketAddr::V4(v4) => format!("for=\"{}:{}\"", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("for=\"[{}]:{}\"", v6.ip(), v6.port()),
      };
      HeaderValue::try_from(value).ok()
    });
    Self { header, forwarded }
  }

  /// Replaces client-supplied `Forwarded` and `X-Forwarded-*` headers, which a client could
  /// spoof, with one `Forwarded` entry for the PROXY source.
  pub(crate) fn apply<B>(&self, req: &mut http::Request<B>) {
    let headers = req.headers_mut();
    let spoofed = headers
      .keys()
      .filter(|name| name.as_str().starts_with("x-forwarded-"))
      .cloned()
      .collect::<Vec<_>>();
    for name in spoofed {
      headers.remove(name);
    }
    match &self.forwarded {
      Some(value) => headers.insert(FORWARDED, value.clone()),
      None => headers.remove(FORWARDED),
    };
    annotate(req.extensions_mut(), self.header.clone());
  }
}
