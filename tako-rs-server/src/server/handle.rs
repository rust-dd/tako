use std::io;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::drain::DrainSignal;
use super::error::WorkerError;
use super::error::WorkerErrorKind;
use crate::ServerConfig;

/// A clonable server startup or background-task failure.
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
    Some(self.0.as_ref())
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

/// The state of one worker thread, or of the multi-threaded server as worker 0.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WorkerState {
  Starting,
  Running,
  Stopped,
  Failed,
}

/// What the workers of one server share: their stop and abort signals and their outcome.
pub(crate) struct Supervisor {
  stop: CancellationToken,
  abort: CancellationToken,
  done: CancellationToken,
  state: Mutex<State>,
  ended: std::sync::Condvar,
  hooks: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
  drains: Vec<DrainSignal>,
}

/// Whom to tell about a shutdown.
#[derive(Default)]
pub(crate) struct Notices {
  /// Run before the server stops accepting.
  pub(super) hooks: Vec<Box<dyn FnOnce() + Send>>,
  /// Begin when it does.
  pub(super) drains: Vec<DrainSignal>,
}

struct State {
  workers: Vec<WorkerState>,
  remaining: usize,
  result: Option<Result<(), ServerError>>,
}

impl Supervisor {
  pub(crate) fn new(workers: usize, notices: Notices) -> Arc<Self> {
    Arc::new(Self {
      stop: CancellationToken::new(),
      abort: CancellationToken::new(),
      done: CancellationToken::new(),
      state: Mutex::new(State {
        workers: vec![WorkerState::Starting; workers],
        remaining: workers,
        result: None,
      }),
      ended: std::sync::Condvar::new(),
      hooks: Mutex::new(notices.hooks),
      drains: notices.drains,
    })
  }

  fn state(&self) -> std::sync::MutexGuard<'_, State> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Resolves once shutdown starts, from the handle or because a worker failed.
  pub(crate) fn stopping(&self) -> tokio_util::sync::WaitForCancellationFutureOwned {
    self.stop.clone().cancelled_owned()
  }

  /// Resolves when the drain deadline passed and remaining work must be dropped.
  pub(crate) fn aborted(&self) -> tokio_util::sync::WaitForCancellationFutureOwned {
    self.abort.clone().cancelled_owned()
  }

  /// Starts shutdown everywhere, as the handle's `trigger` does.
  pub(crate) fn stop_all(&self) {
    self.announce();
    self.stop.cancel();
    self.drains.iter().for_each(DrainSignal::begin);
  }

  /// Runs the shutdown hooks, unless they ran already.
  fn announce(&self) {
    let hooks = std::mem::take(&mut *self.hooks.lock().unwrap_or_else(PoisonError::into_inner));
    for hook in hooks {
      if catch_unwind(AssertUnwindSafe(hook)).is_err() {
        tracing::error!("a shutdown hook panicked");
      }
    }
  }

  pub(crate) fn running(&self, worker: usize) {
    self.state().workers[worker] = WorkerState::Running;
    self.ended.notify_all();
  }

  /// Blocks until no worker is still starting, and returns the failure that stopped one.
  pub(crate) fn wait_started(&self) -> Result<(), ServerError> {
    let mut state = self.state();
    while state.workers.contains(&WorkerState::Starting) {
      state = self
        .ended
        .wait(state)
        .unwrap_or_else(PoisonError::into_inner);
    }
    match &state.result {
      Some(Err(error)) => Err(error.clone()),
      _ => Ok(()),
    }
  }

  /// Records how a worker ended; the first failure stops every other worker.
  pub(crate) fn finished(&self, worker: usize, outcome: Result<(), WorkerError>) {
    let outcome = match outcome {
      Ok(()) if !self.stop.is_cancelled() => Err(WorkerError::new(
        worker,
        WorkerErrorKind::UnexpectedExit,
        io::Error::other("worker exited without a shutdown request"),
      )),
      outcome => outcome,
    };
    let last = {
      let mut state = self.state();
      state.workers[worker] = match &outcome {
        Ok(()) => WorkerState::Stopped,
        Err(_) => WorkerState::Failed,
      };
      if let Err(error) = outcome {
        state.result.get_or_insert(Err(error.into()));
      }
      state.remaining -= 1;
      state.remaining == 0
    };
    if self.state().result.is_some() {
      self.stop_all();
    }
    if last {
      self.state().result.get_or_insert(Ok(()));
      tracing::info!("tako stopped");
      self.done.cancel();
    }
    self.ended.notify_all();
  }

  /// Records a failure that is not one worker's, such as an exceeded shutdown deadline.
  fn fail(&self, error: ServerError) {
    self.state().result.get_or_insert(Err(error));
  }
}

/// Handle to a running server. Dropping it leaves the server running; call
/// [`ServerHandle::shutdown`], or [`ServerHandle::trigger`] and then `join`, to drain it.
pub struct ServerHandle {
  supervisor: Arc<Supervisor>,
  addrs: Vec<SocketAddr>,
  drain_timeout: Duration,
  shutdown_delay: Duration,
  threads: Vec<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
  pub(crate) fn new(
    supervisor: Arc<Supervisor>,
    addrs: Vec<SocketAddr>,
    config: &ServerConfig,
    threads: Vec<std::thread::JoinHandle<()>>,
  ) -> Self {
    Self {
      supervisor,
      addrs,
      drain_timeout: config.drain_timeout,
      shutdown_delay: config.shutdown_delay,
      threads,
    }
  }

  /// Stops accepting and starts draining without waiting for it.
  pub fn trigger(&self) {
    self.supervisor.stop_all();
  }

  /// Waits until every worker stopped, after a shutdown or a failure, without triggering one.
  pub async fn join(&self) {
    self.supervisor.done.cancelled().await;
  }

  /// Waits until the server stopped and returns the first worker failure, if any.
  pub async fn result(&self) -> Result<(), ServerError> {
    self.join().await;
    self.supervisor.state().result.clone().unwrap_or(Ok(()))
  }

  /// Blocks the calling thread until the server stopped; do not call it on a thread that runs
  /// the server, such as inside an `on_current_runtime` server's runtime.
  ///
  /// # Errors
  ///
  /// The first worker failure.
  pub fn wait(mut self) -> Result<(), ServerError> {
    for thread in std::mem::take(&mut self.threads) {
      let _ = thread.join();
    }
    let mut state = self.supervisor.state();
    while state.remaining > 0 {
      state = self
        .supervisor
        .ended
        .wait(state)
        .unwrap_or_else(PoisonError::into_inner);
    }
    state.result.clone().unwrap_or(Ok(()))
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
    self.supervisor.state().workers.clone()
  }

  /// Triggers shutdown and waits at most the smaller of `timeout` and the drain timeout before
  /// dropping what is still running.
  pub async fn shutdown(self, timeout: Duration) {
    self.trigger();
    let deadline = std::pin::pin!(tako_rs_core::rt::sleep(timeout.min(self.drain_timeout)));
    let finished = std::pin::pin!(self.supervisor.done.cancelled());
    if let futures_util::future::Either::Right(_) =
      futures_util::future::select(finished, deadline).await
    {
      self.supervisor.fail(ServerError(Arc::new(io::Error::new(
        io::ErrorKind::TimedOut,
        "server shutdown deadline exceeded",
      ))));
      self.supervisor.abort.cancel();
      self.supervisor.done.cancelled().await;
    }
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
      .field("addrs", &self.addrs)
      .field("drain_timeout", &self.drain_timeout)
      .finish_non_exhaustive()
  }
}
