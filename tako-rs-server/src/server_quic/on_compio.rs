//! The raw QUIC accept loop on compio, over `compio-quic`.

use std::future::Future;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use compio::quic::Connection;
use compio::quic::Endpoint;
use compio::quic::EndpointConfig;
use futures_util::FutureExt;
use futures_util::StreamExt;
use futures_util::future::Either;
use futures_util::stream::FuturesUnordered;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
use tokio_util::sync::CancellationToken;

use crate::ServerConfig;
use crate::quic::BoundEndpoint;
use crate::quic::ConnectionConfig;
use crate::quic::QuicApp;

/// A QUIC endpoint on `socket`; must run inside the compio runtime that drives it.
pub(crate) fn endpoint_on(
  socket: std::net::UdpSocket,
  connections: Arc<ConnectionConfig>,
) -> Result<BoundEndpoint<Endpoint>, BoxError> {
  let socket = compio::net::UdpSocket::from_std(socket)?;
  let endpoint = Endpoint::new(
    socket,
    EndpointConfig::default(),
    Some(connections.base()),
    None,
  )?;
  Ok(BoundEndpoint {
    endpoint,
    connections,
  })
}

/// Serves every connection `bound` accepts with `serve` until `signal`, then cancels the token
/// `serve` got and waits up to the drain timeout.
pub(crate) async fn accept_loop<S, F>(
  bound: BoundEndpoint<Endpoint>,
  signal: impl Future<Output = ()>,
  config: ServerConfig,
  app: QuicApp,
  serve: S,
) -> Result<(), BoxError>
where
  S: Fn(Connection, SocketAddr, CancellationToken, Duration) -> F + 'static,
  F: Future<Output = ()> + 'static,
{
  config.validate()?;

  let BoundEndpoint {
    endpoint,
    connections: connection_config,
  } = bound;
  let name = app.name();
  let serve = Rc::new(serve);
  #[cfg(feature = "tako-tracing")]
  tako_rs_core::tracing::init_tracing();

  let addr_str = endpoint.local_addr()?.to_string();

  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&addr_str, "quic", true).await;

  tracing::debug!("Tako {name} listening on {addr_str}");

  let mut connections = FuturesUnordered::new();
  let drain_timeout = config.drain_timeout;
  let goaway_grace = config.h3_goaway_grace.min(drain_timeout);
  let h3_use_retry = config.h3_use_retry;
  let max_conn_semaphore = config
    .max_connections
    .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
  let conn_shutdown = CancellationToken::new();
  let mut signal = std::pin::pin!(signal);

  loop {
    let accept = std::pin::pin!(endpoint.wait_incoming());
    match futures_util::future::select(accept, signal.as_mut()).await {
      Either::Left((None, _)) => break,
      Either::Left((Some(incoming), _)) => {
        // A retry costs the client a round-trip but proves its address, which stops UDP
        // amplification from spoofed sources.
        if h3_use_retry && !incoming.remote_address_validated() {
          if let Err(e) = incoming.retry() {
            tracing::debug!("{name} retry refused: {e}");
          }
          continue;
        }

        let permit = if let Some(sem) = max_conn_semaphore.as_ref() {
          let acquire = std::pin::pin!(sem.clone().acquire_owned());
          match futures_util::future::select(acquire, signal.as_mut()).await {
            Either::Left((Ok(p), _)) => Some(p),
            Either::Left((Err(_), _)) => continue,
            Either::Right(_) => break,
          }
        } else {
          None
        };
        let serve = Rc::clone(&serve);
        let conn_shutdown = conn_shutdown.clone();
        let incoming =
          match incoming.accept_with(Arc::unwrap_or_clone(connection_config.for_connection())) {
            Ok(incoming) => incoming,
            Err(error) => {
              tracing::error!("QUIC connection failed: {error}");
              continue;
            }
          };

        connections.push(compio::runtime::spawn(async move {
          let _permit = permit;
          match incoming.await {
            Ok(conn) => {
              let remote_addr = conn.remote_address();

              #[cfg(feature = "signals")]
              signal_tx::emit_connection_opened(
                &remote_addr.to_string(),
                true,
                Some(app.protocol()),
              )
              .await;

              serve(conn, remote_addr, conn_shutdown, goaway_grace).await;

              #[cfg(feature = "signals")]
              signal_tx::emit_connection_closed(
                &remote_addr.to_string(),
                true,
                Some(app.protocol()),
              )
              .await;
            }
            Err(e) => {
              tracing::error!("QUIC connection failed: {e}");
            }
          }
        }));
        while connections.next().now_or_never().flatten().is_some() {}
      }
      Either::Right(_) => {
        tracing::debug!("Shutdown signal received, stopping {name}...");
        break;
      }
    }
  }

  conn_shutdown.cancel();
  let deadline = std::time::Instant::now() + drain_timeout;
  if compio::time::timeout_at(deadline, async {
    while connections.next().await.is_some() {}
  })
  .await
  .is_err()
  {
    tracing::warn!(
      "Drain timeout ({:?}) exceeded, aborting {} remaining {name} connections",
      drain_timeout,
      connections.len()
    );
    for connection in connections {
      connection.cancel().await;
    }
  }

  endpoint.close(0u32.into(), b"server shutting down");
  let _ = compio::time::timeout_at(deadline, endpoint.shutdown()).await;
  #[cfg(feature = "http3-qlog")]
  let _ = compio::time::timeout_at(deadline, connection_config.finish()).await;
  tracing::debug!("{name} server shut down gracefully");
  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&addr_str, "quic", true).await;
  Ok(())
}
