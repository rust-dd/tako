//! Tokio HTTP/1 accept loop that reads a PROXY protocol header before each connection.

use std::future::Future;
use std::sync::Arc;

use tako_rs_core::router::Router;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::ShutdownSignal;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::server_support::connection_router;
use tako_rs_core::server_support::serve_h1_fn;
use tako_rs_core::types::BoxError;
use tako_rs_core::types::Request;
use tokio::task::JoinSet;

use super::apply_to_request;
use super::read_proxy_protocol;
use crate::ServerConfig;
use crate::h1_settings::h1_options;

pub(crate) async fn run_proxy_http(
  listener: tokio::net::TcpListener,
  router: Router,
  signal: impl Future<Output = ()> + Send + 'static,
  config: ServerConfig,
  upgrades: UpgradeSupervisor,
) -> Result<(), BoxError> {
  config.validate()?;

  let router = Arc::new(router);

  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;

  tracing::debug!(
    "Tako PROXY protocol HTTP listening on {}",
    listener.local_addr()?
  );

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_started(
    &listener.local_addr()?.to_string(),
    "tcp",
    false,
  )
  .await;

  let mut join_set = JoinSet::new();
  let mut accept_backoff = config.accept_backoff;
  let max_conn_semaphore = config
    .max_connections
    .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
  let drain_timeout = config.drain_timeout;
  let h1 = h1_options(&config, Some(upgrades.registry()));
  let proxy_read_timeout = config.proxy_read_timeout;
  let cancel = tokio_util::sync::CancellationToken::new();
  let stopping = Arc::new(ShutdownSignal::default());
  let mut signal_tasks = JoinSet::new();
  let cancel_for_signal = cancel.clone();
  signal_tasks.spawn(async move {
    signal.await;
    cancel_for_signal.cancel();
  });

  loop {
    tokio::select! {
      result = listener.accept() => {
        let (mut stream, _tcp_addr) = match result {
          Ok(v) => { accept_backoff.reset(); v }
          Err(err) => {
            tracing::warn!("PROXY accept failed: {err}; backing off");
            tokio::select! {
              () = cancel.cancelled() => break,
              () = accept_backoff.sleep_and_grow() => {},
            }
            continue;
          }
        };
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
        let _ = stream.set_nodelay(true);
        let router = connection_router(&router);

        let conn_cancel = cancel.clone();

        let stopping = Arc::clone(&stopping);
        let options = h1.clone();
        join_set.spawn(async move {

          let handshake = tokio::select! {
            biased;
            () = conn_cancel.cancelled() => return,
            result = tokio::time::timeout(proxy_read_timeout, read_proxy_protocol(&mut stream)) => result,
          };
          let proxy_header = match handshake {
              Ok(Ok(h)) => h,
              Ok(Err(e)) => {
                tracing::warn!("Failed to parse PROXY protocol: {e}");
                return;
              }
              Err(_) => {
                tracing::warn!(
                  "PROXY protocol read deadline ({:?}) elapsed; dropping connection",
                  proxy_read_timeout,
                );
                return;
              }
            };

          let io = Leased::new(stream, permit);
          let start = move |mut req: Request| {
            apply_to_request(&mut req, &proxy_header);
            let router = Arc::clone(&router);
            async move { router.dispatch(req).await }
          };
          if let Err(err) = serve_h1_fn(io, options, stopping, tokio::time::sleep, start).await {
            tracing::debug!("PROXY protocol connection failed: {err}");
          }
        });
        while join_set.try_join_next().is_some() {}
      }
      () = cancel.cancelled() => {
        tracing::info!("PROXY protocol HTTP server shutting down...");
        break;
      }
    }
  }

  stopping.trigger();
  upgrades.trigger();
  let drain = tokio::time::timeout(drain_timeout, async {
    while join_set.join_next().await.is_some() {}
    upgrades.join().await;
  });

  if drain.await.is_err() {
    tracing::warn!(
      "Drain timeout exceeded, aborting {} remaining connections",
      join_set.len()
    );
    upgrades.abort();
    join_set.shutdown().await;
    upgrades.join().await;
  }

  tracing::info!("PROXY protocol HTTP server shut down gracefully");
  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_stopped(
    &listener.local_addr()?.to_string(),
    "tcp",
    false,
  )
  .await;
  Ok(())
}
