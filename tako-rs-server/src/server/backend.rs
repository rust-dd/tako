//! The runtimes a server runs on.

#[cfg(feature = "compio")]
mod compio;
#[cfg(not(feature = "compio"))]
pub(super) mod tokio;

#[cfg(feature = "compio")]
pub use self::compio::Compio;
#[cfg(feature = "compio")]
pub(crate) use self::compio::CompioTcpHandler;
#[cfg(all(feature = "udp", feature = "compio"))]
pub(crate) use self::compio::CompioUdpHandler;
#[cfg(all(unix, feature = "compio"))]
pub(crate) use self::compio::CompioUnixHandler;
#[cfg(not(feature = "compio"))]
pub use self::tokio::Tokio;
#[cfg(not(feature = "compio"))]
pub(crate) use self::tokio::TokioTcpHandler;
#[cfg(all(feature = "udp", not(feature = "compio")))]
pub(crate) use self::tokio::TokioUdpHandler;
#[cfg(all(unix, not(feature = "compio")))]
pub(crate) use self::tokio::TokioUnixHandler;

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

pub(crate) mod sealed {
  use std::sync::Arc;

  use crate::serve::mode::ServeMode;
  use crate::server::balance::WorkerBalance;
  use crate::server::error::WorkerError;
  use crate::server::handle::Supervisor;
  use crate::server::per_core::WorkerListener;
  use crate::server::run::Context;

  #[allow(
    private_interfaces,
    private_bounds,
    reason = "sealed: only this crate names, implements or calls it"
  )]
  pub trait Sealed: Sized {
    type TcpHandler: Clone + Send + Sync + 'static;
    #[cfg(feature = "udp")]
    type UdpHandler: Clone + Send + Sync + 'static;
    #[cfg(unix)]
    type UnixHandler: Clone + Send + Sync + 'static;
    #[cfg(feature = "http3")]
    type QuicHandler: Clone + Send + Sync + 'static;

    /// Whether a worker can hand an accepted connection to another one.
    const MOVES_CONNECTIONS: bool;

    /// Runs worker `id` on a runtime of its own until its listeners stop.
    fn run_worker<M: ServeMode>(
      id: usize,
      listeners: Vec<WorkerListener<Self, WorkerBalance>>,
      ctx: Context<M>,
      supervisor: &Arc<Supervisor>,
    ) -> Result<(), WorkerError>
    where
      Self: super::Runtime;
  }
}

/// A runtime a thread-per-core server can run on.
pub trait Runtime: sealed::Sealed + Copy + Send + 'static {}

/// A runtime whose threads share one task queue and steal from each other.
#[diagnostic::on_unimplemented(
  message = "`{Self}` runs one thread per core and has no work-stealing mode",
  label = "use `.thread_per_core(Backend::Compio)` instead"
)]
pub trait WorkStealing: Runtime {}
