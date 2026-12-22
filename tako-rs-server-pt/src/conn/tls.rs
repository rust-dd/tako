use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::TlsInfo;
use tako_rs_core::server_support::ConnCtx;
use tako_rs_core::server_support::ConnDriver;
use tako_rs_core::server_support::ConnectionTimer;
use tako_rs_core::server_support::http_service_with_upgrades;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio_rustls::TlsAcceptor;

use super::Conn;

/// The multi-thread `Server`'s default handshake deadline.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn serve<S>(acceptor: TlsAcceptor, conn: Conn<S>)
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
  let Conn {
    io,
    peer,
    router,
    upgrades,
    stopping,
    header_read_timeout,
    worker_id,
  } = conn;
  let stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(io)).await {
    Ok(Ok(stream)) => stream,
    Ok(Err(err)) => {
      tracing::debug!("worker {worker_id}: TLS handshake with {peer} failed: {err}");
      return;
    }
    Err(_) => {
      tracing::debug!("worker {worker_id}: TLS handshake with {peer} timed out");
      return;
    }
  };

  let session = stream.get_ref().1;
  let alpn = session.alpn_protocol().map(Bytes::copy_from_slice);
  let tls = TlsInfo {
    alpn: alpn.clone(),
    sni: session.server_name().map(Arc::<str>::from),
    version: session.protocol_version().map(version_label),
  };

  #[cfg(feature = "http2")]
  if alpn.as_deref() == Some(b"h2") {
    let conn = Conn {
      io: stream,
      peer,
      router,
      upgrades,
      stopping,
      header_read_timeout,
      worker_id,
    };
    super::h2::serve(conn, ConnInfo::h2_tls(peer, tls)).await;
    return;
  }

  let ctx = Rc::new(ConnCtx::new(Arc::clone(&router), peer));
  let service = http_service_with_upgrades(router, ConnInfo::h1_tls(peer, tls), upgrades);
  let mut http = http1::Builder::new();
  http
    .keep_alive(true)
    .pipeline_flush(true)
    .timer(ConnectionTimer::new())
    .header_read_timeout(header_read_timeout);
  let connection = http
    .serve_connection(TokioIo::new(stream), service)
    .with_upgrades();
  let driven = ConnDriver::new(
    connection,
    http1::UpgradeableConnection::graceful_shutdown,
    stopping,
    ctx,
    None,
  );
  match driven.await {
    Some(Err(err)) if err.is_incomplete_message() => {
      tracing::debug!("worker {worker_id}: TLS client disconnected mid-message: {err}");
    }
    Some(Err(err)) => tracing::error!("worker {worker_id}: TLS connection error: {err}"),
    _ => {}
  }
}

fn version_label(version: rustls::ProtocolVersion) -> &'static str {
  match version {
    rustls::ProtocolVersion::TLSv1_3 => "TLSv1.3",
    rustls::ProtocolVersion::TLSv1_2 => "TLSv1.2",
    rustls::ProtocolVersion::TLSv1_1 => "TLSv1.1",
    rustls::ProtocolVersion::TLSv1_0 => "TLSv1.0",
    _ => "unknown",
  }
}
