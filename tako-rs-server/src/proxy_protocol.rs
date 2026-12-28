//! PROXY protocol v1 (text) and v2 (binary) parsing, for the real client address a load balancer
//! such as `HAProxy` or AWS NLB prepends to each TCP connection.
//!
//! # Examples
//!
//! ## With a raw TCP listener
//! ```rust,no_run
//! # #[cfg(not(feature = "compio"))]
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
//! # #[cfg(feature = "compio")]
//! # fn example() {}
//! ```
//!
//! ## HTTP server with PROXY protocol
//! ```rust,no_run
//! # #[cfg(not(feature = "compio"))]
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
//! # #[cfg(feature = "compio")]
//! # fn example() -> Result<(), tako::ServerError> {
//! # tako::Server::builder()
//! #   .thread_per_core(tako::Backend::Compio)
//! #   .listen(tako::server::Proxy(tako::server::Http1), "0.0.0.0:8080")
//! #   .serve(tako::router::Router::new())
//! # }
//! ```

use std::io;
use std::net::SocketAddr;
use std::ops::ControlFlow;

use tako_rs_core::conn_info::ConnInfo;
use tako_rs_proto::proxy::Parsed;
pub use tako_rs_proto::proxy::ProxyHeader;
pub use tako_rs_proto::proxy::ProxyTlsInfo;
pub use tako_rs_proto::proxy::ProxyTlv;
pub use tako_rs_proto::proxy::ProxyTransport;
pub use tako_rs_proto::proxy::ProxyVersion;

/// Reads a v1 or v2 header and leaves the stream at the first byte after it; an unrecognized or
/// malformed header is an `InvalidData` error.
#[cfg(not(feature = "compio"))]
pub async fn read_proxy_protocol<R: tokio::io::AsyncReadExt + Unpin>(
  reader: &mut R,
) -> io::Result<ProxyHeader> {
  let mut buf = Vec::new();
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

/// Reads a v1 or v2 header and leaves the stream at the first byte after it; an unrecognized or
/// malformed header is an `InvalidData` error.
#[cfg(feature = "compio")]
pub async fn read_proxy_protocol<R: compio::io::AsyncRead>(
  reader: &mut R,
) -> io::Result<ProxyHeader> {
  use compio::buf::IntoInner;
  use compio::buf::IoBuf;

  let mut buf = Vec::new();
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
      if header.crc32c_verified == Some(false) {
        tracing::warn!("PROXY v2 CRC32C mismatch — header may be corrupt or spoofed");
      }
      Ok(ControlFlow::Break(header))
    }
    Parsed::Invalid(err) => Err(io::Error::new(io::ErrorKind::InvalidData, err)),
  }
}

/// Replaces client-supplied `Forwarded` and `X-Forwarded-*` headers, which a client could spoof,
/// with one `Forwarded` entry for the PROXY source, and makes that source the request's peer.
pub(crate) fn apply_to_request<B>(req: &mut http::Request<B>, header: &ProxyHeader) {
  let headers = req.headers_mut();
  headers.remove(http::header::FORWARDED);
  headers.remove("x-forwarded-for");
  headers.remove("x-forwarded-host");
  headers.remove("x-forwarded-proto");

  if let Some(addr) = header.source {
    if let Ok(value) = http::HeaderValue::from_str(&forwarded_for(addr)) {
      headers.insert(http::header::FORWARDED, value);
    }
    req.extensions_mut().insert(addr);
    req.extensions_mut().insert(ConnInfo::tcp(addr));
  }
  req.extensions_mut().insert(header.clone());
}

fn forwarded_for(addr: SocketAddr) -> String {
  match addr {
    SocketAddr::V4(v4) => format!("for=\"{}:{}\"", v4.ip(), v4.port()),
    SocketAddr::V6(v6) => format!("for=\"[{}]:{}\"", v6.ip(), v6.port()),
  }
}
