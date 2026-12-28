//! Tokio HTTP/1 accept loop over a Unix domain socket.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::UnixPeerAddr;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::ShutdownSignal;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::server_support::connection_router;
use tako_rs_core::server_support::respond;
use tako_rs_core::server_support::serve_h1_fn;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
use tako_rs_core::types::Request;
use tokio::task::JoinSet;

use super::listener::bind_unix_listener;
use crate::ServerConfig;
use crate::h1_settings::h1_options;
use crate::unix_path::is_abstract_path;

pub(crate) async fn run_http(
  path: &Path,
  router: Router,
  signal: impl Future<Output = ()> + Send + 'static,
  config: ServerConfig,
  upgrades: UpgradeSupervisor,
) -> Result<(), BoxError> {
  config.validate()?;

  let listener = bind_unix_listener(path).await?;
  run_listener(listener, path, router, signal, config, upgrades).await
}

pub(crate) async fn run_listener(
  listener: tokio::net::UnixListener,
  path: &Path,
  router: Router,
  signal: impl Future<Output = ()> + Send + 'static,
  config: ServerConfig,
  upgrades: UpgradeSupervisor,
) -> Result<(), BoxError> {
  config.validate()?;

  let router = Arc::new(router);

  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;

  tracing::debug!("Tako Unix HTTP listening on {}", path.display());

  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&path.to_string_lossy(), "unix", false).await;

  let mut join_set = JoinSet::new();
  let mut accept_backoff = config.accept_backoff;
  let max_conn_semaphore = config
    .max_connections
    .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
  let drain_timeout = config.drain_timeout;
  let h1 = h1_options(&config, Some(upgrades.registry()));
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
        let (stream, addr) = match result {
          Ok(v) => { accept_backoff.reset(); v }
          Err(err) => {
            tracing::warn!("Unix accept failed: {err}; backing off");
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
        let io = Leased::new(stream, permit);
        let router = connection_router(&router);
        let peer_addr = UnixPeerAddr {
          path: addr.as_pathname().map(std::path::Path::to_path_buf),
        };
        let info = ConnInfo::unix(peer_addr.path.clone());
        let options = h1.clone();
        let stopping = Arc::clone(&stopping);
        join_set.spawn(async move {
          let start = move |mut req: Request| {
            req.extensions_mut().insert(peer_addr.clone());
            respond(Arc::clone(&router), req, &info)
          };
          if let Err(err) = serve_h1_fn(io, options, stopping, tokio::time::sleep, start).await {
            tracing::debug!("Unix socket connection failed: {err}");
          }
        });
        while join_set.try_join_next().is_some() {}
      }
      () = cancel.cancelled() => {
        tracing::info!("Unix HTTP server shutting down...");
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

  if !is_abstract_path(path) {
    let _ = std::fs::remove_file(path);
  }
  tracing::info!("Unix HTTP server shut down gracefully");
  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&path.to_string_lossy(), "unix", false).await;
  Ok(())
}
