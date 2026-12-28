//! HTTP/3 on tako's engine over `quinn-proto`: one driver per UDP socket owns the endpoint and its
//! connections and polls request handlers inline, with no task per connection or per request.

mod conn;
mod control;
mod driver;
mod handlers;
mod request;
mod response;
mod udp;
mod wake;
#[cfg(feature = "webtransport")]
mod wt;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use quinn_proto::VarInt;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::Config;
#[cfg(feature = "compio")]
pub(crate) use udp::CompioSocket;
use udp::Socket;
#[cfg(not(feature = "compio"))]
pub(crate) use udp::TokioSocket;

use crate::ServerConfig;
use crate::quic::ConnectionConfig;

/// Work besides requests a driver polls, such as lifecycle signals.
#[cfg(not(feature = "compio"))]
type Task = Pin<Box<dyn Future<Output = ()> + Send>>;
#[cfg(feature = "compio")]
type Task = Pin<Box<dyn Future<Output = ()>>>;

/// The `ServerConfig` fields a driver reads.
struct Settings {
  engine: Config,
  goaway_grace: Duration,
  drain_timeout: Duration,
  retry: bool,
  max_connections: Option<usize>,
}

impl Settings {
  fn new(config: &ServerConfig) -> Self {
    // Browsers require extended CONNECT, datagrams and the session limit before a session.
    #[cfg(feature = "webtransport")]
    let engine = Config {
      enable_connect_protocol: true,
      enable_datagram: true,
      webtransport_sessions: Some(1),
      ..Config::default()
    };
    #[cfg(not(feature = "webtransport"))]
    let engine = Config::default();
    Self {
      engine,
      goaway_grace: config.h3_goaway_grace.min(config.drain_timeout),
      drain_timeout: config.drain_timeout,
      retry: config.h3_use_retry,
      max_connections: config.max_connections,
    }
  }
}

/// Serves HTTP/3 on `socket` until `stop`, then sends GOAWAY, gives requests the GOAWAY grace
/// and connections the drain timeout.
pub(crate) async fn serve<M: Mode, S: Socket>(
  socket: S,
  listener: Arc<ConnectionConfig>,
  router: Arc<Router<M>>,
  config: &ServerConfig,
  stop: impl Future<Output = ()>,
) -> Result<(), BoxError> {
  let addr = socket.local_addr()?.to_string();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&addr, "quic", true).await;
  tracing::debug!("Tako HTTP/3 listening on {addr}");
  let settings = Settings::new(config);
  let mut driver = driver::Driver::new(socket, Arc::clone(&listener), settings, router, stop)?;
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
  tracing::debug!("HTTP/3 server shut down gracefully");
  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&addr, "quic", true).await;
  Ok(served?)
}

fn varint(code: Code) -> VarInt {
  VarInt::from_u64(code.0).unwrap_or(VarInt::from_u32(0x102))
}
