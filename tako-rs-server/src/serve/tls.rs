//! The TLS handshake of an accepted connection, the same on both runtimes.

use std::time::Duration;

use rustls::ServerConnection;
use tako_rs_core::conn_info::TlsInfo;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;

/// Runs the handshake for at most `timeout`, on a session that `prepare` saw first; `None` once
/// it failed or `cancel` ended it.
pub(crate) async fn handshake<S>(
  acceptor: &TlsAcceptor,
  io: S,
  prepare: impl FnOnce(&mut ServerConnection),
  timeout: Duration,
  cancel: &CancellationToken,
) -> Option<(TlsStream<S>, TlsInfo)>
where
  S: AsyncRead + AsyncWrite + Unpin,
{
  let accepted = async {
    match acceptor.accept_with(io, prepare).into_fallible().await {
      Ok(stream) => Ok(stream),
      Err((err, mut io)) => {
        // The alert that tells the client why may still be in a buffer.
        let _ = io.flush().await;
        Err(err)
      }
    }
  };
  let accepted = tokio::select! {
    biased;
    () = cancel.cancelled() => return None,
    accepted = tako_rs_core::rt::timeout(timeout, accepted) => accepted,
  };
  match accepted {
    Ok(Ok(stream)) => {
      let info = crate::serve::tls_info(stream.get_ref().1);
      Some((stream, info))
    }
    Ok(Err(err)) => {
      tracing::debug!("TLS handshake failed: {err}");
      None
    }
    Err(_) => {
      tracing::warn!("TLS handshake timed out after {timeout:?}");
      None
    }
  }
}
