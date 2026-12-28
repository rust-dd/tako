//! Raw TCP accept loops that hand each stream to a `Tcp` listener's handler, on Tokio or compio.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use crate::ServerConfig;

#[cfg(not(feature = "compio"))]
pub(crate) async fn run_listener<F, S>(
  listener: tokio::net::TcpListener,
  handler: F,
  signal: S,
  config: ServerConfig,
) -> std::io::Result<()>
where
  F: Fn(
      tokio::net::TcpStream,
      SocketAddr,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>
    + Send
    + Sync
    + 'static,
  S: Future<Output = ()> + Send + 'static,
{
  config.validate()?;

  tracing::debug!("TCP server listening on {}", listener.local_addr()?);

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_started(
    &listener.local_addr()?.to_string(),
    "tcp",
    false,
  )
  .await;

  let handler = Arc::new(handler);
  let mut join_set = tokio::task::JoinSet::new();

  tokio::pin!(signal);

  loop {
    tokio::select! {
      biased;
      () = &mut signal => {
        tracing::debug!("TCP server shutting down, draining {} connections", join_set.len());
        break;
      }
      _ = join_set.join_next(), if !join_set.is_empty() => {}
      result = listener.accept(), if config.max_connections.is_none_or(|max| join_set.len() < max) => {
        let (stream, peer_addr) = result?;
        let _ = stream.set_nodelay(true);
        let handler = Arc::clone(&handler);

        join_set.spawn(async move {
          if let Err(e) = handler(stream, peer_addr).await {
            tracing::error!("TCP connection error from {peer_addr}: {e}");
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
  tako_rs_core::signals::transport::emit_server_stopped(
    &listener.local_addr()?.to_string(),
    "tcp",
    false,
  )
  .await;
  Ok(())
}

#[cfg(feature = "compio")]
pub(crate) async fn run_listener<F, S>(
  listener: compio::net::TcpListener,
  handler: F,
  signal: S,
  config: ServerConfig,
) -> std::io::Result<()>
where
  F: Fn(compio::net::TcpStream, SocketAddr) -> Pin<Box<dyn Future<Output = std::io::Result<()>>>>
    + Send
    + Sync
    + 'static,
  S: Future<Output = ()> + 'static,
{
  use futures_util::FutureExt;
  use futures_util::StreamExt;

  config.validate()?;

  tracing::debug!("TCP server listening on {}", listener.local_addr()?);

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_started(
    &listener.local_addr()?.to_string(),
    "tcp",
    false,
  )
  .await;

  let handler = Arc::new(handler);
  let mut connections = futures_util::stream::FuturesUnordered::new();

  let signal = std::pin::pin!(signal);
  let mut signal = signal;

  loop {
    while connections.next().now_or_never().flatten().is_some() {}

    if config
      .max_connections
      .is_some_and(|max| connections.len() >= max)
    {
      let completed = std::pin::pin!(connections.next());
      match futures_util::future::select(&mut signal, completed).await {
        futures_util::future::Either::Left(_) => break,
        futures_util::future::Either::Right(_) => continue,
      }
    }

    let accept_fut = listener.accept();
    let accept_fut = std::pin::pin!(accept_fut);

    match futures_util::future::select(&mut signal, accept_fut).await {
      futures_util::future::Either::Right((result, _)) => {
        let (stream, peer_addr) = result?;
        let _ = stream.set_nodelay(true);
        let handler = Arc::clone(&handler);

        connections.push(compio::runtime::spawn(async move {
          if let Err(e) = handler(stream, peer_addr).await {
            tracing::error!("TCP connection error from {peer_addr}: {e}");
          }
        }));
      }
      futures_util::future::Either::Left(_) => {
        tracing::debug!(
          "TCP server shutting down, draining {} connections",
          connections.len()
        );
        break;
      }
    }
  }

  if compio::time::timeout(config.drain_timeout, async {
    while connections.next().await.is_some() {}
  })
  .await
  .is_err()
  {
    for connection in connections {
      connection.cancel().await;
    }
  }

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_stopped(
    &listener.local_addr()?.to_string(),
    "tcp",
    false,
  )
  .await;
  Ok(())
}
