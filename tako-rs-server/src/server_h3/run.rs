use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tako_rs_core::router::Router;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
use tokio_util::sync::CancellationToken;

use super::connection::handle_connection;
use crate::ServerConfig;
use crate::h3_common::endpoint::BoundEndpoint;
use crate::h3_common::endpoint::ConnectionConfig;
use crate::h3_common::endpoint::QuicApp;

/// A QUIC endpoint on `socket`; must run inside the Tokio runtime that drives it.
pub(crate) fn endpoint_on(
  socket: std::net::UdpSocket,
  connections: Arc<ConnectionConfig>,
) -> Result<BoundEndpoint<quinn::Endpoint>, BoxError> {
  let endpoint = quinn::Endpoint::new(
    quinn::EndpointConfig::default(),
    Some(connections.base()),
    socket,
    Arc::new(quinn::TokioRuntime),
  )?;
  Ok(BoundEndpoint {
    endpoint,
    connections,
  })
}

pub(crate) async fn run_endpoint(
  bound: BoundEndpoint<quinn::Endpoint>,
  router: Arc<Router>,
  signal: Option<impl Future<Output = ()> + Send + 'static>,
  config: ServerConfig,
) -> Result<(), BoxError> {
  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;
  let serve = move |conn, remote_addr, shutdown, goaway_grace| {
    let router = router.clone();
    async move {
      if let Err(e) = handle_connection(conn, router, remote_addr, shutdown, goaway_grace).await {
        tracing::error!("HTTP/3 connection error: {e}");
      }
    }
  };
  accept_loop(bound, signal, config, QuicApp::H3, serve).await
}

/// Serves every connection `bound` accepts with `serve` until `signal`, then cancels the token
/// `serve` got and waits up to the drain timeout.
pub(crate) async fn accept_loop<S, F>(
  bound: BoundEndpoint<quinn::Endpoint>,
  signal: Option<impl Future<Output = ()> + Send + 'static>,
  config: ServerConfig,
  app: QuicApp,
  serve: S,
) -> Result<(), BoxError>
where
  S: Fn(quinn::Connection, SocketAddr, CancellationToken, Duration) -> F + Send + Sync + 'static,
  F: Future<Output = ()> + Send + 'static,
{
  config.validate()?;

  let BoundEndpoint {
    endpoint,
    connections,
  } = bound;
  let name = app.name();
  let serve = Arc::new(serve);

  let addr_str = endpoint.local_addr()?.to_string();

  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&addr_str, "quic", true).await;

  tracing::debug!("Tako {name} listening on {addr_str}");

  let mut join_set = tokio::task::JoinSet::new();
  let drain_timeout = config.drain_timeout;
  let goaway_grace = config.h3_goaway_grace.min(drain_timeout);
  let h3_use_retry = config.h3_use_retry;
  let max_conn_semaphore = config
    .max_connections
    .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));

  let conn_shutdown = CancellationToken::new();

  let cancel = CancellationToken::new();
  let mut signal_tasks = tokio::task::JoinSet::new();
  if let Some(s) = signal {
    let cancel_for_signal = cancel.clone();
    signal_tasks.spawn(async move {
      s.await;
      cancel_for_signal.cancel();
    });
  }

  loop {
    tokio::select! {
      maybe_conn = endpoint.accept() => {
        let Some(incoming) = maybe_conn else { break };

        // A retry costs the client a round-trip but proves its address, which stops UDP
        // amplification from spoofed sources.
        if h3_use_retry && !incoming.remote_address_validated() {
          if let Err(e) = incoming.retry() {
            tracing::debug!("{name} retry refused: {e}");
          }
          continue;
        }

        let permit = if let Some(sem) = &max_conn_semaphore {
          tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            permit = sem.clone().acquire_owned() => match permit {
              Ok(p) => Some(p),
              Err(_) => continue,
            },
          }
        } else {
          None
        };
        let conn_shutdown = conn_shutdown.clone();
        let incoming = match incoming.accept_with(connections.for_connection()) {
          Ok(incoming) => incoming,
          Err(error) => {
            tracing::error!("QUIC connection failed: {error}");
            continue;
          }
        };

        let serve = Arc::clone(&serve);
        join_set.spawn(async move {
          match incoming.await {
            Ok(conn) => {
              let remote_addr = conn.remote_address();

              #[cfg(feature = "signals")]
              signal_tx::emit_connection_opened(&remote_addr.to_string(), true, Some(app.protocol())).await;

              serve(conn, remote_addr, conn_shutdown, goaway_grace).await;

              #[cfg(feature = "signals")]
              signal_tx::emit_connection_closed(&remote_addr.to_string(), true, Some(app.protocol())).await;
            }
            Err(e) => {
              tracing::error!("QUIC connection failed: {e}");
            }
          }

          drop(permit);
        });
        while join_set.try_join_next().is_some() {}
      }
      () = cancel.cancelled() => {
        tracing::debug!("Shutdown signal received, stopping {name}...");
        break;
      }
    }
  }

  conn_shutdown.cancel();
  let deadline = tokio::time::Instant::now() + drain_timeout;
  let drain = tokio::time::timeout_at(deadline, async {
    while join_set.join_next().await.is_some() {}
  });

  if drain.await.is_err() {
    tracing::warn!(
      "Drain timeout ({:?}) exceeded, aborting {} remaining {name} connections",
      drain_timeout,
      join_set.len()
    );
    join_set.shutdown().await;
  }

  endpoint.close(0u32.into(), b"server shutting down");
  let _ = tokio::time::timeout_at(deadline, endpoint.wait_idle()).await;
  #[cfg(feature = "http3-qlog")]
  let _ = tokio::time::timeout_at(deadline, connections.finish()).await;
  signal_tasks.shutdown().await;
  tracing::debug!("{name} server shut down gracefully");
  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&addr_str, "quic", true).await;
  Ok(())
}
