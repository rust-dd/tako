use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use super::error::WorkerError;
use super::listener::Listener;
use super::supervisor::Supervisor;
use super::supervisor::WorkerState;
use crate::ServerConfig;

/// A clonable server startup or background-task failure. It prints as the error it holds, so
/// [`source`](std::error::Error::source) is what caused that one.
#[derive(Debug, Clone)]
pub struct ServerError(pub(crate) Arc<dyn std::error::Error + Send + Sync>);

impl ServerError {
  /// Returns the underlying error if it is an `E`.
  pub fn downcast_ref<E: std::error::Error + 'static>(&self) -> Option<&E> {
    self.0.downcast_ref()
  }
}

impl std::fmt::Display for ServerError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.0.fmt(f)
  }
}

impl std::error::Error for ServerError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    self.0.source()
  }
}

impl From<tako_rs_core::types::BoxError> for ServerError {
  fn from(error: tako_rs_core::types::BoxError) -> Self {
    Self(Arc::from(error))
  }
}

impl From<std::io::Error> for ServerError {
  fn from(error: std::io::Error) -> Self {
    Self(Arc::new(error))
  }
}

impl From<WorkerError> for ServerError {
  fn from(error: WorkerError) -> Self {
    Self(Arc::new(error))
  }
}

impl From<crate::config::ServerConfigError> for ServerError {
  fn from(error: crate::config::ServerConfigError) -> Self {
    Self(Arc::new(error))
  }
}

impl From<tako_rs_core::router_state::MissingRouteState> for ServerError {
  fn from(error: tako_rs_core::router_state::MissingRouteState) -> Self {
    Self(Arc::new(error))
  }
}

impl From<anyhow::Error> for ServerError {
  fn from(error: anyhow::Error) -> Self {
    Self(Arc::from(tako_rs_core::types::BoxError::from(error)))
  }
}

impl From<String> for ServerError {
  fn from(message: String) -> Self {
    Self(Arc::from(tako_rs_core::types::BoxError::from(message)))
  }
}

impl From<&'static str> for ServerError {
  fn from(message: &'static str) -> Self {
    Self(Arc::from(tako_rs_core::types::BoxError::from(message)))
  }
}

/// Handle to a running server. Dropping it leaves the server running; call
/// [`ServerHandle::shutdown`], or [`ServerHandle::trigger`] and then `join`, to drain it.
pub struct ServerHandle {
  supervisor: Arc<Supervisor>,
  listeners: Vec<Listener>,
  addrs: Vec<SocketAddr>,
  drain_timeout: Duration,
  shutdown_delay: Duration,
  threads: Vec<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
  pub(crate) fn new(
    supervisor: Arc<Supervisor>,
    listeners: Vec<Listener>,
    config: &ServerConfig,
    threads: Vec<std::thread::JoinHandle<()>>,
  ) -> Self {
    Self {
      supervisor,
      addrs: (listeners.iter())
        .filter_map(Listener::local_addr)
        .collect(),
      listeners,
      drain_timeout: config.drain_timeout,
      shutdown_delay: config.shutdown_delay,
      threads,
    }
  }

  /// The handle once every worker runs; if one could not start, its failure once the others
  /// stopped, which frees their addresses.
  pub(super) fn started(self) -> Result<Self, ServerError> {
    match self.supervisor.wait_started() {
      Ok(()) => Ok(self),
      Err(error) => {
        let _ = self.wait();
        Err(error)
      }
    }
  }

  /// Stops accepting and starts draining without waiting for it.
  pub fn trigger(&self) {
    self.supervisor.stop_all();
  }

  /// Waits until every worker stopped, after a shutdown or a failure, without triggering one.
  pub async fn join(&self) {
    self.supervisor.done().await;
  }

  /// Waits until the server stopped and returns the first worker failure, if any.
  pub async fn result(&self) -> Result<(), ServerError> {
    self.join().await;
    self.supervisor.result()
  }

  /// Blocks the calling thread until the server stopped; do not call it on a thread that runs
  /// the server, such as inside an `on_current_runtime` server's runtime.
  ///
  /// # Errors
  ///
  /// The first worker failure, or a shutdown that ended without a blocked worker.
  pub fn wait(mut self) -> Result<(), ServerError> {
    if self.supervisor.wait() {
      for thread in self.threads.drain(..) {
        let _ = thread.join();
      }
    }
    self.supervisor.result()
  }

  /// What the server listens on, in `listen` order.
  pub fn listeners(&self) -> &[Listener] {
    &self.listeners
  }

  /// The first listener's bound address, with the port a port-zero bind chose.
  pub fn local_addr(&self) -> Option<SocketAddr> {
    self.addrs.first().copied()
  }

  /// Every TCP and UDP listener's bound address, in `listen` order; Unix and vsock have none.
  pub fn local_addrs(&self) -> &[SocketAddr] {
    &self.addrs
  }

  /// Each worker's state, indexed by worker; the multi-threaded server has one.
  pub fn workers(&self) -> Vec<WorkerState> {
    self.supervisor.workers()
  }

  /// Triggers shutdown and waits at most the smaller of `timeout` and the drain timeout before
  /// dropping what is still running. A handler that blocks its thread cannot be dropped: five
  /// seconds later this returns without it, as `join` and `wait` do.
  ///
  /// # Errors
  ///
  /// The first worker failure, or an [`io::Error`](std::io::Error) of the kind
  /// [`TimedOut`](std::io::ErrorKind::TimedOut) when work took too long and was dropped.
  pub async fn shutdown(self, timeout: Duration) -> Result<(), ServerError> {
    let timeout = timeout.min(self.drain_timeout);
    self.supervisor.stop_within(timeout);
    let deadline = std::pin::pin!(tako_rs_core::rt::sleep(timeout));
    let finished = std::pin::pin!(self.supervisor.done());
    if let futures_util::future::Either::Right(_) =
      futures_util::future::select(finished, deadline).await
    {
      self.supervisor.abort();
      self.supervisor.done().await;
    }
    self.supervisor.complete()
  }

  /// Waits for Ctrl+C, SIGTERM or a worker failure, then drains the server for up to
  /// [`ServerHandle::drain_timeout`]. After a signal, `ServerConfig::shutdown_delay` comes first.
  ///
  /// # Errors
  ///
  /// A signal handler that could not install, or the first worker failure.
  pub async fn shutdown_on_signal(self) -> Result<(), ServerError> {
    let signalled = self.signalled().await;
    self.trigger();
    let result = self.result().await;
    signalled.and(result)
  }

  /// Waits for Ctrl+C, SIGTERM or the server's end, and after a signal for the shutdown delay.
  pub(super) async fn signalled(&self) -> Result<(), ServerError> {
    let ended = std::pin::pin!(self.join());
    let signal = std::pin::pin!(tako_rs_core::server_support::shutdown_signal());
    match futures_util::future::select(ended, signal).await {
      futures_util::future::Either::Left(_) => Ok(()),
      futures_util::future::Either::Right((Ok(()), ended)) => {
        self.supervisor.announce();
        if !self.shutdown_delay.is_zero() {
          tracing::info!("shutting down in {:?}", self.shutdown_delay);
          let again = std::pin::pin!(tako_rs_core::server_support::shutdown_signal());
          let delay = std::pin::pin!(tako_rs_core::rt::sleep(self.shutdown_delay));
          let early = futures_util::future::select(ended, again);
          futures_util::future::select(early, delay).await;
        }
        Ok(())
      }
      futures_util::future::Either::Right((Err(error), _)) => Err(error.into()),
    }
  }

  /// `ServerConfig::drain_timeout`, which also caps [`ServerHandle::shutdown`].
  #[inline]
  pub fn drain_timeout(&self) -> Duration {
    self.drain_timeout
  }
}

impl std::fmt::Debug for ServerHandle {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ServerHandle")
      .field("listeners", &self.listeners)
      .field("drain_timeout", &self.drain_timeout)
      .finish_non_exhaustive()
  }
}
