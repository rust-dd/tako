//! Raw Unix domain socket servers on Tokio.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use tokio::task::JoinSet;

use crate::ServerConfig;

pub(crate) async fn run_listener<F, S>(
  listener: tokio::net::UnixListener,
  path: &Path,
  handler: F,
  signal: S,
  config: ServerConfig,
) -> std::io::Result<()>
where
  F: Fn(
      tokio::net::UnixStream,
      tokio::net::unix::SocketAddr,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>
    + Send
    + Sync
    + 'static,
  S: Future<Output = ()> + Send + 'static,
{
  config.validate()?;

  tracing::debug!("Unix socket server listening on {}", path.display());

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_started(&path.to_string_lossy(), "unix", false)
    .await;

  let handler = Arc::new(handler);
  let mut join_set = JoinSet::new();

  tokio::pin!(signal);

  loop {
    tokio::select! {
      biased;
      () = &mut signal => {
        tracing::debug!("Unix socket server shutting down, draining {} connections", join_set.len());
        break;
      }
      _ = join_set.join_next(), if !join_set.is_empty() => {}
      result = listener.accept(), if config.max_connections.is_none_or(|max| join_set.len() < max) => {
        let (stream, addr) = result?;
        let handler = Arc::clone(&handler);

        join_set.spawn(async move {
          if let Err(e) = handler(stream, addr).await {
            tracing::error!("Unix socket connection error: {e}");
          }
        });
      }
    }
  }

  if tokio::time::timeout(config.drain_timeout, async {
    while join_set.join_next().await.is_some() {}
  })
  .await
  .is_err()
  {
    join_set.shutdown().await;
  }

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_stopped(&path.to_string_lossy(), "unix", false)
    .await;
  Ok(())
}
