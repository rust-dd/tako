//! Raw UDP loops that hand each datagram to a `Udp` listener's handler, one per runtime.

use std::future::Future;
use std::sync::Arc;

use crate::ServerConfig;
use crate::server::handler::UdpHandler;
use crate::server::supervisor::Drain;

/// Runs a task per datagram; a thread-per-core worker's stay on its `LocalSet`.
pub(crate) async fn run_socket<S>(
  socket: tokio::net::UdpSocket,
  handler: UdpHandler<crate::Tokio>,
  signal: S,
  config: ServerConfig,
) -> std::io::Result<Drain>
where
  S: Future + Send + 'static,
{
  config.validate()?;

  let socket = Arc::new(socket);
  let mut tasks = tokio::task::JoinSet::new();
  let local = socket.local_addr()?;
  tracing::debug!("UDP server listening on {local}");

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_started(
    &socket.local_addr()?.to_string(),
    "udp",
    false,
  )
  .await;

  let mut buf = vec![0u8; 65535];
  let mut backoff = config.accept_backoff;

  tokio::pin!(signal);

  loop {
    tokio::select! {
      biased;
      _ = &mut signal => {
        tracing::debug!("UDP server shutting down");
        break;
      }
      _ = tasks.join_next(), if !tasks.is_empty() => {}
      result = socket.recv_from(&mut buf) => {
        let (len, peer) = match result {
          Ok(received) => {
            backoff.reset();
            received
          }
          // Windows reports with it that an earlier reply found no socket.
          Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
          // ENOBUFS and EBADF share an `ErrorKind`; only a socket that is gone loses its address.
          Err(err) if socket.local_addr().is_err() => return Err(err),
          Err(err) => {
            tracing::warn!("UDP receive on {local} failed: {err}; backing off");
            tokio::select! {
              biased;
              _ = &mut signal => break,
              () = backoff.sleep_and_grow() => continue,
            }
          }
        };
        if config.max_connections.is_some_and(|max| tasks.len() >= max) {
          continue;
        }

        let data = buf[..len].to_vec();
        handler.spawn(&mut tasks, (data, peer, Arc::clone(&socket)), drop);
      }
    }
  }

  let mut drain = Drain::Done;
  if tokio::time::timeout(config.drain_timeout, async {
    while tasks.join_next().await.is_some() {}
  })
  .await
  .is_err()
  {
    drain = Drain::Cut;
    tracing::warn!(
      "{local}: drain timeout ({:?}) exceeded, dropping {} datagram handlers",
      config.drain_timeout,
      tasks.len()
    );
    tasks.shutdown().await;
  }

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_stopped(
    &socket.local_addr()?.to_string(),
    "udp",
    false,
  )
  .await;
  Ok(drain)
}

#[cfg(feature = "compio")]
pub(crate) async fn run_socket_compio<S>(
  socket: compio::net::UdpSocket,
  handler: UdpHandler<crate::Compio>,
  signal: S,
  config: ServerConfig,
) -> std::io::Result<Drain>
where
  S: Future + 'static,
{
  use futures_util::FutureExt;
  use futures_util::StreamExt;

  config.validate()?;

  // compio is thread-per-core; the Arc<UdpSocket> never crosses threads.
  #[allow(clippy::arc_with_non_send_sync)]
  let socket = Arc::new(socket);
  let local = socket.local_addr()?;
  tracing::debug!("UDP server listening on {local}");

  let mut tasks = futures_util::stream::FuturesUnordered::new();

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_started(
    &socket.local_addr()?.to_string(),
    "udp",
    false,
  )
  .await;

  let signal = std::pin::pin!(signal);
  let mut signal = signal;
  let mut backoff = config.accept_backoff;
  let mut buf = Vec::with_capacity(65535);

  loop {
    while tasks.next().now_or_never().flatten().is_some() {}

    let recv_fut = socket.recv_from(std::mem::take(&mut buf));
    let recv_fut = std::pin::pin!(recv_fut);

    match futures_util::future::select(&mut signal, recv_fut).await {
      futures_util::future::Either::Right((compio::BufResult(result, received), _)) => {
        buf = received;
        let (len, peer) = match result {
          Ok(received) => {
            backoff.reset();
            received
          }
          // Windows reports with it that an earlier reply found no socket.
          Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
          // ENOBUFS and EBADF share an `ErrorKind`; only a socket that is gone loses its address.
          Err(err) if socket.local_addr().is_err() => return Err(err),
          Err(err) => {
            tracing::warn!("UDP receive on {local} failed: {err}; backing off");
            let sleep = std::pin::pin!(backoff.sleep_and_grow());
            match futures_util::future::select(sleep, &mut signal).await {
              futures_util::future::Either::Left(_) => continue,
              futures_util::future::Either::Right(_) => break,
            }
          }
        };
        while tasks.next().now_or_never().flatten().is_some() {}

        if config.max_connections.is_some_and(|max| tasks.len() >= max) {
          continue;
        }

        let data = buf[..len].to_vec();
        let socket = Arc::clone(&socket);
        let handler = handler.clone();
        tasks.push(compio::runtime::spawn(async move {
          handler.call_local((data, peer, socket)).await;
        }));
      }
      futures_util::future::Either::Left(_) => {
        tracing::debug!("UDP server shutting down");
        break;
      }
    }
  }

  let mut drain = Drain::Done;
  if compio::time::timeout(config.drain_timeout, async {
    while tasks.next().await.is_some() {}
  })
  .await
  .is_err()
  {
    drain = Drain::Cut;
    tracing::warn!(
      "{local}: drain timeout ({:?}) exceeded, dropping {} datagram handlers",
      config.drain_timeout,
      tasks.len()
    );
    for task in tasks {
      task.cancel().await;
    }
  }

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_stopped(
    &socket.local_addr()?.to_string(),
    "udp",
    false,
  )
  .await;
  Ok(drain)
}
