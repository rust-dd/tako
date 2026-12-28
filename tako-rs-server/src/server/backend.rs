//! The runtimes a server runs on.

#[cfg(feature = "compio")]
mod compio;
pub(super) mod tokio;

#[cfg(feature = "compio")]
pub use self::compio::Compio;
pub use self::tokio::Tokio;

/// Picks a server's runtime: `Backend::Tokio`, or `Backend::Compio` with the `compio` feature.
#[derive(Debug, Clone, Copy)]
pub struct Backend;

#[allow(
  non_upper_case_globals,
  reason = "they read as enum variants where a server picks its runtime"
)]
impl Backend {
  pub const Tokio: Tokio = Tokio;
  #[cfg(feature = "compio")]
  pub const Compio: Compio = Compio;
}

pub(crate) mod sealed {
  use std::sync::Arc;

  use crate::serve::mode::ServeMode;
  use crate::server::balance::WorkerBalance;
  use crate::server::error::WorkerError;
  use crate::server::per_core::WorkerListener;
  use crate::server::run::Context;
  use crate::server::supervisor::Supervisor;

  #[allow(
    private_interfaces,
    private_bounds,
    reason = "sealed: only this crate names, implements or calls it"
  )]
  pub trait Sealed: Sized {
    /// What a raw TCP handler gets.
    type TcpStream: 'static;
    /// What a raw Unix-socket handler gets.
    #[cfg(unix)]
    type UnixStream: 'static;
    /// What a raw UDP handler replies on.
    #[cfg(feature = "udp")]
    type UdpSocket: 'static;

    const NAME: &'static str;

    /// Whether several workers can read one UDP socket; if not, the first one reads for all.
    #[cfg(feature = "udp")]
    const SHARES_UDP: bool;

    /// Whether it has vsock sockets, which compio lacks.
    #[cfg(all(target_os = "linux", feature = "vsock"))]
    const VSOCK: bool;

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
