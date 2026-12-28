//! The runtimes a server runs on.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

/// Picks a server's runtime: `Backend::Tokio`, or `Backend::Compio` with the `compio` feature.
#[derive(Debug, Clone, Copy)]
pub struct Backend;

#[allow(
  non_upper_case_globals,
  reason = "they read as enum variants where a server picks its runtime"
)]
impl Backend {
  #[cfg(not(feature = "compio"))]
  pub const Tokio: Tokio = Tokio;
  #[cfg(feature = "compio")]
  pub const Compio: Compio = Compio;
}

/// Tokio: a current-thread runtime per core, or one work-stealing runtime.
#[cfg(not(feature = "compio"))]
#[derive(Debug, Clone, Copy, Default)]
pub struct Tokio;

/// Compio: a completion-based runtime per core, on `io_uring`, IOCP or kqueue.
#[cfg(feature = "compio")]
#[derive(Debug, Clone, Copy, Default)]
pub struct Compio;

pub(crate) mod sealed {
  pub trait Sealed {}
}

#[cfg(not(feature = "compio"))]
impl sealed::Sealed for Tokio {}
#[cfg(feature = "compio")]
impl sealed::Sealed for Compio {}

/// A runtime a thread-per-core server can run on.
pub trait Runtime: sealed::Sealed + Copy + Send + 'static {
  #[doc(hidden)]
  type TcpHandler: Clone + Send + Sync + 'static;
  #[doc(hidden)]
  #[cfg(feature = "udp")]
  type UdpHandler: Clone + Send + Sync + 'static;
  #[doc(hidden)]
  #[cfg(unix)]
  type UnixHandler: Clone + Send + Sync + 'static;
  #[doc(hidden)]
  #[cfg(feature = "http3")]
  type QuicHandler: Clone + Send + Sync + 'static;
}

/// A runtime whose threads share one task queue and steal from each other.
#[diagnostic::on_unimplemented(
  message = "`{Self}` runs one thread per core and has no work-stealing mode",
  label = "use `.thread_per_core(Backend::Compio)` instead"
)]
pub trait WorkStealing: Runtime {}

#[cfg(not(feature = "compio"))]
pub(crate) type TokioTcpHandler = Arc<
  dyn Fn(tokio::net::TcpStream, SocketAddr) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>>
    + Send
    + Sync,
>;

#[cfg(all(feature = "udp", not(feature = "compio")))]
pub(crate) type TokioUdpHandler = Arc<
  dyn Fn(Vec<u8>, SocketAddr, Arc<tokio::net::UdpSocket>) -> Pin<Box<dyn Future<Output = ()> + Send>>
    + Send
    + Sync,
>;

#[cfg(all(unix, not(feature = "compio")))]
pub(crate) type TokioUnixHandler = Arc<
  dyn Fn(
      tokio::net::UnixStream,
      tako_rs_core::conn_info::UnixPeerAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>>
    + Send
    + Sync,
>;

#[cfg(all(feature = "http3", not(feature = "compio")))]
pub(crate) type TokioQuicHandler =
  Arc<dyn Fn(crate::RawQuicSession) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[cfg(not(feature = "compio"))]
impl Runtime for Tokio {
  type TcpHandler = TokioTcpHandler;
  #[cfg(feature = "udp")]
  type UdpHandler = TokioUdpHandler;
  #[cfg(unix)]
  type UnixHandler = TokioUnixHandler;
  #[cfg(feature = "http3")]
  type QuicHandler = TokioQuicHandler;
}

#[cfg(not(feature = "compio"))]
impl WorkStealing for Tokio {}

#[cfg(feature = "compio")]
pub(crate) type CompioTcpHandler = Arc<
  dyn Fn(compio::net::TcpStream, SocketAddr) -> Pin<Box<dyn Future<Output = io::Result<()>>>>
    + Send
    + Sync,
>;

#[cfg(all(feature = "udp", feature = "compio"))]
pub(crate) type CompioUdpHandler = Arc<
  dyn Fn(Vec<u8>, SocketAddr, Arc<compio::net::UdpSocket>) -> Pin<Box<dyn Future<Output = ()>>>
    + Send
    + Sync,
>;

#[cfg(all(unix, feature = "compio"))]
pub(crate) type CompioUnixHandler = Arc<
  dyn Fn(
      compio::net::UnixStream,
      tako_rs_core::conn_info::UnixPeerAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>>>>
    + Send
    + Sync,
>;

#[cfg(all(feature = "http3", feature = "compio"))]
pub(crate) type CompioQuicHandler =
  Arc<dyn Fn(crate::RawQuicSession) -> Pin<Box<dyn Future<Output = ()>>> + Send + Sync>;

#[cfg(feature = "compio")]
impl Runtime for Compio {
  type TcpHandler = CompioTcpHandler;
  #[cfg(feature = "udp")]
  type UdpHandler = CompioUdpHandler;
  #[cfg(unix)]
  type UnixHandler = CompioUnixHandler;
  #[cfg(feature = "http3")]
  type QuicHandler = CompioQuicHandler;
}
