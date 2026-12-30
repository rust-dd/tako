//! QUIC on `quinn-proto` for the HTTP/3 and raw QUIC listeners: one driver per UDP socket owns
//! the endpoint and its connections and runs the application on them, with no task per connection.

mod app;
mod closing;
mod config;
mod driver;
mod fair;
mod flow;
#[cfg(feature = "http3-qlog")]
mod qlog;
mod raw;
mod route;
mod session;
#[cfg(target_os = "linux")]
mod steer;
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
pub(crate) use fair::Fair;
pub(crate) use flow::Quic;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
pub use raw::QuicError;
pub(crate) use raw::Raw;
pub use raw::RawQuicSession;
pub(crate) use route::Seat;
pub use session::DatagramError;
pub(crate) use session::Session;
pub use stream::BidiStream;
pub use stream::RecvStream;
pub use stream::SendStream;
use tako_rs_core::router::Locality;
use tako_rs_core::rt::NotLocal;
#[cfg(feature = "signals")]
use tako_rs_core::signals::app_signals;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
#[cfg(feature = "compio")]
pub(crate) use udp::CompioSocket;
pub(crate) use udp::Socket;
pub(crate) use udp::TokioSocket;
pub(crate) use wake::Ready;

use crate::ServerConfig;
use crate::server::supervisor::Drain;

/// A boxed task that may move between threads.
pub(crate) type SendTask = Pin<Box<dyn Future<Output = ()> + Send>>;
/// A boxed task that stays on the thread that polls it.
pub(crate) type LocalTask = Pin<Box<dyn Future<Output = ()>>>;

/// Work besides requests a driver polls, such as lifecycle signals and session handlers.
pub(crate) trait Tasks {
  fn push(&mut self, task: SendTask);

  /// A `!Send` task, which a multi-threaded server's driver refuses.
  fn push_local(&mut self, task: LocalTask) -> Result<(), NotLocal>;

  /// Whether `push_local` takes a task.
  #[cfg(feature = "webtransport")]
  fn is_local(&self) -> bool;
}

/// A driver's tasks, of the locality of its worker: local on a thread-per-core worker.
pub(crate) struct TaskSet<L: Locality>(FuturesUnordered<Fair<L::Task>>);

impl<L: Locality> TaskSet<L> {
  pub(crate) fn new() -> Self {
    Self(FuturesUnordered::new())
  }

  /// Polls the tasks until none is ready.
  pub(crate) fn poll(&mut self, cx: &mut std::task::Context<'_>) {
    while let std::task::Poll::Ready(Some(())) = self.0.poll_next_unpin(cx) {}
  }
}

impl<L: Locality> Tasks for TaskSet<L> {
  fn push(&mut self, task: SendTask) {
    self.0.push(Fair::new(L::task(task)));
  }

  fn push_local(&mut self, task: LocalTask) -> Result<(), NotLocal> {
    self.0.push(Fair::new(L::local_task(task)?));
    Ok(())
  }

  #[cfg(feature = "webtransport")]
  fn is_local(&self) -> bool {
    L::LOCAL
  }
}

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

/// Serves `app` on `socket` until `stop`, then gives connections the app's grace period and the
/// drain timeout; the driver's tasks have locality `L`.
pub(crate) async fn serve<A: App, S: Socket, L: Locality>(
  socket: S,
  seat: Seat,
  listener: Arc<ConnectionConfig>,
  app: A,
  config: &ServerConfig,
  stop: impl Future<Output = ()>,
) -> Result<Drain, BoxError> {
  let addr = socket.local_addr()?.to_string();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&addr, "quic", true).await;
  tracing::debug!("Tako {} listening on {addr}", A::NAME);
  let settings = driver::Settings {
    grace: app.grace().min(config.drain_timeout),
    drain_timeout: config.drain_timeout,
    retry: config.h3_use_retry,
    windows: flow::Windows::new(config),
  };
  let mut driver =
    driver::Driver::<_, _, _, L>::new(socket, seat, Arc::clone(&listener), settings, app, stop)?;
  let served = std::future::poll_fn(|cx| driver.poll(cx)).await;
  let (deadline, drain) = (driver.drain_deadline(), driver.drained());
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
  served?;
  Ok(drain)
}

/// Emits a connection's opened or closed signal as a driver task, once `opened` changes `state`.
#[cfg(feature = "signals")]
pub(crate) fn signal(
  tasks: &mut dyn Tasks,
  state: &mut bool,
  peer: std::net::SocketAddr,
  opened: bool,
  protocol: &'static str,
) {
  if std::mem::replace(state, opened) == opened || !app_signals().has_listeners() {
    return;
  }
  tasks.push(Box::pin(async move {
    if opened {
      signal_tx::emit_connection_opened(peer, true, Some(protocol)).await;
    } else {
      signal_tx::emit_connection_closed(peer, true, Some(protocol)).await;
    }
  }));
}
