//! What the workers of one server share, and how its shutdown ends.

use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use tako_rs_core::server_support::DrainSignal;
use tokio_util::sync::CancellationToken;

use super::error::WorkerError;
use super::error::WorkerErrorKind;
use super::handle::ServerError;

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
  drain_timeout: Duration,
}

/// How a listener ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Drain {
  /// All its work was done.
  Done,
  /// It dropped what took too long.
  Cut,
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
  /// When the shutdown that has begun must be over.
  deadline: Option<Instant>,
  /// Work was dropped because it took too long.
  cut: bool,
  /// Blocking code still held a worker long after the deadline.
  given_up: bool,
}

/// How long past the deadline of a shutdown workers may take to drop what they still run.
const DROP_TIME: Duration = Duration::from_secs(5);

impl Supervisor {
  pub(crate) fn new(workers: usize, notices: Notices, drain_timeout: Duration) -> Arc<Self> {
    Arc::new(Self {
      stop: CancellationToken::new(),
      abort: CancellationToken::new(),
      done: CancellationToken::new(),
      state: Mutex::new(State {
        workers: vec![WorkerState::Starting; workers],
        remaining: workers,
        result: None,
        deadline: None,
        cut: false,
        given_up: false,
      }),
      ended: std::sync::Condvar::new(),
      hooks: Mutex::new(notices.hooks),
      drains: notices.drains,
      drain_timeout,
    })
  }

  fn state(&self) -> std::sync::MutexGuard<'_, State> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Resolves once shutdown starts, from the handle or because a worker failed, with the time by
  /// which it must be over.
  pub(crate) fn stopping(self: &Arc<Self>) -> impl Future<Output = Instant> + Send + use<> {
    let supervisor = Arc::clone(self);
    async move {
      supervisor.stop.cancelled().await;
      let deadline = supervisor.state().deadline;
      deadline.unwrap_or_else(Instant::now)
    }
  }

  /// Resolves when the drain deadline passed and remaining work must be dropped.
  pub(crate) fn aborted(&self) -> tokio_util::sync::WaitForCancellationFutureOwned {
    self.abort.clone().cancelled_owned()
  }

  /// Starts shutdown everywhere, as the handle's `trigger` does.
  pub(crate) fn stop_all(self: &Arc<Self>) {
    self.stop_within(self.drain_timeout);
  }

  /// [`Self::stop_all`] with a deadline `timeout` from now, unless there is an earlier one.
  pub(super) fn stop_within(self: &Arc<Self>, timeout: Duration) {
    self.announce();
    let now = Instant::now();
    let deadline = now.checked_add(timeout).unwrap_or(now);
    let earlier = {
      let mut state = self.state();
      let earlier = state.deadline;
      state.deadline = Some(earlier.map_or(deadline, |at| at.min(deadline)));
      earlier
    };
    self.ended.notify_all();
    if earlier.is_none() {
      let supervisor = Arc::clone(self);
      let watch = std::thread::Builder::new().name("tako-shutdown".to_owned());
      if let Err(error) = watch.spawn(move || supervisor.watch()) {
        tracing::warn!("blocking code can hold this shutdown past its deadline: {error}");
      }
    }
    self.stop.cancel();
    self.drains.iter().for_each(DrainSignal::begin);
  }

  /// Waits for the workers, and ends the shutdown without those that blocking code holds: a
  /// thread cannot be stopped from outside.
  fn watch(&self) {
    let mut state = self.state();
    while state.remaining > 0
      && let Some(at) = state.deadline
    {
      let now = Instant::now();
      let left = at.saturating_duration_since(now) + DROP_TIME;
      let left = left.saturating_sub(now.saturating_duration_since(at));
      if left.is_zero() {
        break;
      }
      state = self
        .ended
        .wait_timeout(state, left)
        .unwrap_or_else(PoisonError::into_inner)
        .0;
    }
    if state.remaining > 0 {
      tracing::error!(
        "{} of {} workers did not stop: a handler blocks its thread",
        state.remaining,
        state.workers.len()
      );
      state.given_up = true;
      state.result.get_or_insert_with(|| Err(late()));
      drop(state);
      self.done.cancel();
      self.ended.notify_all();
    }
  }

  /// Runs the shutdown hooks, unless they ran already.
  pub(super) fn announce(&self) {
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
  pub(crate) fn finished(self: &Arc<Self>, worker: usize, outcome: Result<(), WorkerError>) {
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
      state.cut |= state.deadline.is_some_and(|at| at <= Instant::now());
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

  /// Tells the workers to drop what they still run past the deadline.
  pub(super) fn abort(&self) {
    self.state().result.get_or_insert_with(|| Err(late()));
    self.abort.cancel();
  }

  /// Resolves once every worker stopped, or the shutdown ended without some.
  pub(super) async fn done(&self) {
    self.done.cancelled().await;
  }

  /// The first failure, once the server stopped.
  pub(super) fn result(&self) -> Result<(), ServerError> {
    self.state().result.clone().unwrap_or(Ok(()))
  }

  /// A listener ended without a failure.
  pub(crate) fn drained(&self, drain: Drain) {
    self.state().cut |= drain == Drain::Cut;
  }

  /// [`Self::result`], or an error if work was dropped.
  pub(super) fn complete(&self) -> Result<(), ServerError> {
    self.result()?;
    if self.state().cut {
      return Err(late());
    }
    Ok(())
  }

  /// Blocks until [`Self::done`]; `false` if some workers still run.
  pub(super) fn wait(&self) -> bool {
    let mut state = self.state();
    while state.remaining > 0 && !state.given_up {
      state = self
        .ended
        .wait(state)
        .unwrap_or_else(PoisonError::into_inner);
    }
    state.remaining == 0
  }

  pub(super) fn workers(&self) -> Vec<WorkerState> {
    self.state().workers.clone()
  }
}

/// A worker's runtime. Its drop gives blocking tasks until the deadline of the shutdown, where
/// Tokio's own would wait for them without end.
pub(crate) struct WorkerRuntime {
  runtime: Option<tokio::runtime::Runtime>,
  supervisor: Arc<Supervisor>,
}

impl WorkerRuntime {
  pub(crate) fn new(runtime: tokio::runtime::Runtime, supervisor: &Arc<Supervisor>) -> Self {
    Self {
      runtime: Some(runtime),
      supervisor: Arc::clone(supervisor),
    }
  }
}

impl std::ops::Deref for WorkerRuntime {
  type Target = tokio::runtime::Runtime;

  fn deref(&self) -> &Self::Target {
    self.runtime.as_ref().expect("taken only by its drop")
  }
}

impl Drop for WorkerRuntime {
  fn drop(&mut self) {
    let Some(runtime) = self.runtime.take() else {
      return;
    };
    if std::thread::panicking() {
      return runtime.shutdown_background();
    }
    let deadline = self.supervisor.state().deadline;
    runtime.shutdown_timeout(deadline.map_or(self.supervisor.drain_timeout, |at| {
      at.saturating_duration_since(Instant::now())
    }));
  }
}

fn late() -> ServerError {
  ServerError(Arc::new(io::Error::new(
    io::ErrorKind::TimedOut,
    "server shutdown deadline exceeded",
  )))
}
