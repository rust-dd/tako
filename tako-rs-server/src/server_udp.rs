//! Raw UDP loops that hand each datagram to a `Udp` listener's handler, on Tokio or compio.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

#[cfg(feature = "compio")]
use futures_util::FutureExt;
#[cfg(feature = "compio")]
use futures_util::StreamExt;

use crate::ServerConfig;

#[cfg(not(feature = "compio"))]
pub(crate) async fn run_socket<F, S>(
  socket: tokio::net::UdpSocket,
  handler: F,
  signal: S,
  config: ServerConfig,
) -> std::io::Result<()>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<tokio::net::UdpSocket>) -> Pin<Box<dyn Future<Output = ()> + Send>>
    + Send
    + Sync
    + 'static,
  S: Future<Output = ()> + Send + 'static,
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

  let handler = Arc::new(handler);
  let mut buf = vec![0u8; 65535];
  let mut backoff = config.accept_backoff;

  tokio::pin!(signal);

  loop {
    tokio::select! {
      biased;
      () = &mut signal => {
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
          // ENOBUFS and EBADF share an `ErrorKind`; only a socket that is gone loses its address.
          Err(err) if socket.local_addr().is_err() => return Err(err),
          Err(err) => {
            tracing::warn!("UDP receive on {local} failed: {err}; backing off");
            tokio::select! {
              biased;
              () = &mut signal => break,
              () = backoff.sleep_and_grow() => continue,
            }
          }
        };
        if config.max_connections.is_some_and(|max| tasks.len() >= max) {
          continue;
        }

        let data = buf[..len].to_vec();
        let socket = Arc::clone(&socket);
        let handler = Arc::clone(&handler);

        tasks.spawn(async move {
          handler(data, peer, socket).await;
        });
      }
    }
  }

  if tokio::time::timeout(config.drain_timeout, async {
    while tasks.join_next().await.is_some() {}
  })
  .await
  .is_err()
  {
    tasks.shutdown().await;
  }

  #[cfg(feature = "signals")]
  tako_rs_core::signals::transport::emit_server_stopped(
    &socket.local_addr()?.to_string(),
    "udp",
    false,
  )
  .await;
  Ok(())
}

#[cfg(feature = "compio")]
pub(crate) async fn run_socket<F, S>(
  socket: compio::net::UdpSocket,
  handler: F,
  signal: S,
  config: ServerConfig,
) -> std::io::Result<()>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<compio::net::UdpSocket>) -> Pin<Box<dyn Future<Output = ()>>>
    + Send
    + Sync
    + 'static,
  S: Future<Output = ()> + 'static,
{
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

  let handler = Arc::new(handler);
  let signal = std::pin::pin!(signal);
  let mut signal = signal;
  let mut backoff = config.accept_backoff;

  loop {
    while tasks.next().now_or_never().flatten().is_some() {}

    let buf = vec![0u8; 65535];
    let recv_fut = socket.recv_from(buf);
    let recv_fut = std::pin::pin!(recv_fut);

    match futures_util::future::select(&mut signal, recv_fut).await {
      futures_util::future::Either::Right((compio::BufResult(result, buf_out), _)) => {
        let (len, peer) = match result {
          Ok(received) => {
            backoff.reset();
            received
          }
          // ENOBUFS and EBADF share an `ErrorKind`; only a socket that is gone loses its address.
          Err(err) if socket.local_addr().is_err() => return Err(err),
          Err(err) => {
            tracing::warn!("UDP receive on {local} failed: {err}; backing off");
            let sleep = std::pin::pin!(compio::time::sleep(backoff.current_and_grow()));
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

        let mut buf = buf_out;
        buf.truncate(len);
        let socket = Arc::clone(&socket);
        let handler = Arc::clone(&handler);

        tasks.push(compio::runtime::spawn(async move {
          handler(buf, peer, socket).await;
        }));
      }
      futures_util::future::Either::Left(_) => {
        tracing::debug!("UDP server shutting down");
        break;
      }
    }
  }

  if compio::time::timeout(config.drain_timeout, async {
    while tasks.next().await.is_some() {}
  })
  .await
  .is_err()
  {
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
  Ok(())
}
