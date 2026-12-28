//! Linux vsock HTTP/1 accept loop, for guest VM and host traffic that bypasses the network stack.

use std::future::Future;
use std::sync::Arc;

use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::PeerAddr;
use tako_rs_core::conn_info::Transport;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::ShutdownSignal;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::server_support::serve_h1;
use tako_rs_core::types::BoxError;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_vsock::VsockListener;

use crate::ServerConfig;
use crate::h1_settings::h1_options;

pub(crate) async fn run_listener(
  listener: VsockListener,
  cid: u32,
  port: u32,
  router: Router,
  signal: impl Future<Output = ()> + Send + 'static,
  config: ServerConfig,
  upgrades: UpgradeSupervisor,
) -> Result<(), BoxError> {
  config.validate()?;

  let router = Arc::new(router);

  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_started(&format!("{cid}:{port}"), "vsock", false)
    .await;

  tracing::info!("Tako vsock HTTP listening on cid={cid} port={port}");

  let mut join_set = JoinSet::new();
  let mut accept_backoff = config.accept_backoff;
  let max_conn_semaphore = config.max_connections.map(|n| Arc::new(Semaphore::new(n)));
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
        let (stream, peer) = match result {
          Ok(v) => { accept_backoff.reset(); v }
          Err(err) => {
            tracing::warn!("vsock accept failed: {err}; backing off");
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
        let router = Arc::clone(&router);
        let options = h1.clone();
        let stopping = Arc::clone(&stopping);
        join_set.spawn(async move {
          let info = ConnInfo {
            peer: PeerAddr::Other(format!("vsock:{}:{}", peer.cid(), peer.port())),
            transport: Transport::Http1,
            tls: None,
          };
          if let Err(err) = serve_h1(io, &router, info, options, stopping).await {
            tracing::debug!("vsock connection failed: {err}");
          }
        });
        while join_set.try_join_next().is_some() {}
      }
      () = cancel.cancelled() => {
        tracing::info!("vsock HTTP server shutting down...");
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
      "Drain timeout ({:?}) exceeded, aborting {} remaining vsock connections",
      drain_timeout,
      join_set.len()
    );
    upgrades.abort();
    join_set.shutdown().await;
    upgrades.join().await;
  }

  tracing::info!("vsock HTTP server shut down gracefully");
  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_stopped(&format!("{cid}:{port}"), "vsock", false)
    .await;
  Ok(())
}
