//! QUIC on `quinn-proto` for the HTTP/3 and raw QUIC listeners: one driver per UDP socket owns
//! the endpoint and its connections and runs the application on them, with no task per connection.

mod app;
mod config;
mod driver;
#[cfg(feature = "http3-qlog")]
mod qlog;
#[cfg(feature = "webtransport")]
mod session;
#[cfg(feature = "webtransport")]
pub(crate) mod stream;
mod udp;
mod wake;

use std::collections::HashMap;
use std::future::Future;
use std::hash::BuildHasherDefault;
use std::hash::Hasher;
use std::pin::Pin;
use std::sync::Arc;

pub(crate) use app::App;
pub(crate) use app::Conn;
pub(crate) use app::Io;
pub(crate) use config::ConnectionConfig;
#[cfg(feature = "webtransport")]
pub use session::DatagramError;
#[cfg(feature = "webtransport")]
pub(crate) use session::Session;
#[cfg(feature = "webtransport")]
pub use stream::BidiStream;
#[cfg(feature = "webtransport")]
pub use stream::RecvStream;
#[cfg(feature = "webtransport")]
pub use stream::SendStream;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
#[cfg(feature = "compio")]
pub(crate) use udp::CompioSocket;
pub(crate) use udp::Socket;
#[cfg(not(feature = "compio"))]
pub(crate) use udp::TokioSocket;
pub(crate) use wake::Ready;

use crate::ServerConfig;

/// Work besides requests a driver polls, such as lifecycle signals and session handlers.
#[cfg(not(feature = "compio"))]
pub(crate) type Task = Pin<Box<dyn Future<Output = ()> + Send>>;
#[cfg(feature = "compio")]
pub(crate) type Task = Pin<Box<dyn Future<Output = ()>>>;

/// Streams by ID: peers cannot pick colliding IDs, as each new one must be the next.
pub(crate) type StreamMap<V> = HashMap<quinn_proto::StreamId, V, BuildHasherDefault<IdHasher>>;

#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
  fn finish(&self) -> u64 {
    self.0
  }

  fn write(&mut self, bytes: &[u8]) {
    for &byte in bytes {
      self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
  }

  fn write_u64(&mut self, id: u64) {
    self.0 = id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
  }
}

/// A raw QUIC endpoint with the config of its connections.
pub(crate) struct BoundEndpoint<E> {
  pub(crate) endpoint: E,
  pub(crate) connections: std::sync::Arc<ConnectionConfig>,
}

/// Serves `app` on `socket` until `stop`, then gives connections the app's grace period and the
/// drain timeout.
pub(crate) async fn serve<A: App, S: Socket>(
  socket: S,
  listener: Arc<ConnectionConfig>,
  app: A,
  config: &ServerConfig,
  stop: impl Future<Output = ()>,
) -> Result<(), BoxError> {
  let addr = socket.local_addr()?.to_string();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&addr, "quic", true).await;
  tracing::debug!("Tako {} listening on {addr}", A::NAME);
  let settings = driver::Settings {
    grace: app.grace().min(config.drain_timeout),
    drain_timeout: config.drain_timeout,
    retry: config.h3_use_retry,
    max_connections: config.max_connections,
  };
  let mut driver = driver::Driver::new(socket, Arc::clone(&listener), settings, app, stop)?;
  let served = std::future::poll_fn(|cx| driver.poll(cx)).await;
  let deadline = driver.drain_deadline();
  drop(driver);
  #[cfg(feature = "http3-qlog")]
  if let Some(deadline) = deadline {
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    let _ = tako_rs_core::rt::timeout(left, listener.finish()).await;
  }
  #[cfg(not(feature = "http3-qlog"))]
  let _ = (deadline, listener);
  tracing::debug!("{} server shut down gracefully", A::NAME);
  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&addr, "quic", true).await;
  Ok(served?)
}

/// Emits a connection's opened or closed signal as a driver task.
#[cfg(feature = "signals")]
pub(crate) fn signal(
  tasks: &mut futures_util::stream::FuturesUnordered<Task>,
  peer: std::net::SocketAddr,
  opened: bool,
  protocol: &'static str,
) {
  let peer = peer.to_string();
  tasks.push(Box::pin(async move {
    if opened {
      signal_tx::emit_connection_opened(&peer, true, Some(protocol)).await;
    } else {
      signal_tx::emit_connection_closed(&peer, true, Some(protocol)).await;
    }
  }));
}
