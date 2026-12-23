use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::TlsInfo;
use tako_rs_core::server_support::serve_h1;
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
    super::serve_h2(
      stream,
      &router,
      ConnInfo::h2_tls(peer, tls),
      stopping,
      header_read_timeout,
      worker_id,
    )
    .await;
    return;
  }

  let options = super::h1_options(header_read_timeout, upgrades);
  let info = ConnInfo::h1_tls(peer, tls);
  if let Err(err) = serve_h1(stream, &router, info, options, stopping).await {
    tracing::debug!("worker {worker_id}: TLS connection error: {err}");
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
