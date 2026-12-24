//! One connection on a compio worker, served by the protocol its listener speaks.

#[cfg(feature = "tls")]
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use cyper_core::HyperStream;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::ShutdownSignal;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::serve_h1_with;
#[cfg(feature = "http2")]
use tako_rs_core::server_support::serve_h2_with;
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::compat::FuturesAsyncReadCompatExt;

use crate::per_thread::options::h1_options;
#[cfg(feature = "http2")]
use crate::per_thread::options::h2_options;
use crate::per_thread::protocol::WorkerProtocol;

pub(crate) struct Conn {
  pub(crate) stream: compio::net::TcpStream,
  pub(crate) permit: Option<OwnedSemaphorePermit>,
  pub(crate) peer: SocketAddr,
  pub(crate) router: Arc<Router>,
  pub(crate) upgrades: UpgradeRegistry,
  pub(crate) stopping: Arc<ShutdownSignal>,
  pub(crate) header_read_timeout: Option<Duration>,
  pub(crate) worker_id: usize,
}

impl WorkerProtocol {
  pub(crate) async fn serve(&self, conn: Conn) {
    let worker_id = conn.worker_id;
    let result = match self {
      Self::Http1 => {
        let info = ConnInfo::tcp(conn.peer);
        let io = Leased::new(HyperStream::new_plain(conn.stream).compat(), conn.permit);
        let options = h1_options(conn.header_read_timeout, conn.upgrades);
        let sleep = compio::time::sleep;
        serve_h1_with(io, &conn.router, info, options, conn.stopping, sleep).await
      }
      #[cfg(feature = "http2")]
      Self::H2c => {
        let info = ConnInfo::h2c(conn.peer);
        let io = Leased::new(HyperStream::new_plain(conn.stream).compat(), conn.permit);
        let options = h2_options(conn.header_read_timeout);
        let sleep = compio::time::sleep;
        serve_h2_with(io, &conn.router, info, options, conn.stopping, sleep).await
      }
      #[cfg(feature = "tls")]
      Self::Tls(acceptor) => serve_tls(acceptor, conn).await,
    };
    if let Err(err) = result {
      tracing::debug!("worker {worker_id}: connection error: {err}");
    }
  }
}

/// Completes the handshake, then serves HTTP/2 when ALPN chose `h2` and HTTP/1.1 otherwise.
#[cfg(feature = "tls")]
async fn serve_tls(acceptor: &compio::tls::TlsAcceptor, conn: Conn) -> io::Result<()> {
  let handshake = acceptor.accept(conn.stream);
  let stream =
    match compio::time::timeout(crate::per_thread::options::HANDSHAKE_TIMEOUT, handshake).await {
      Ok(Ok(stream)) => stream,
      Ok(Err(err)) => {
        tracing::debug!(
          "worker {}: TLS handshake with {} failed: {err}",
          conn.worker_id,
          conn.peer
        );
        return Ok(());
      }
      Err(_) => {
        tracing::debug!(
          "worker {}: TLS handshake with {} timed out",
          conn.worker_id,
          conn.peer
        );
        return Ok(());
      }
    };
  let alpn = stream
    .negotiated_alpn()
    .map(|alpn| bytes::Bytes::copy_from_slice(&alpn));
  let tls = tako_rs_core::conn_info::TlsInfo {
    alpn: alpn.clone(),
    sni: None,
    version: None,
  };
  let io = Leased::new(HyperStream::new_tls(stream).compat(), conn.permit);
  let sleep = compio::time::sleep;
  #[cfg(feature = "http2")]
  if alpn.as_deref() == Some(b"h2") {
    let info = ConnInfo::h2_tls(conn.peer, tls);
    let options = h2_options(conn.header_read_timeout);
    return serve_h2_with(io, &conn.router, info, options, conn.stopping, sleep).await;
  }
  let info = ConnInfo::h1_tls(conn.peer, tls);
  let options = h1_options(conn.header_read_timeout, conn.upgrades);
  serve_h1_with(io, &conn.router, info, options, conn.stopping, sleep).await
}
