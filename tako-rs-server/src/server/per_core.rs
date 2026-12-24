//! The thread-per-core worker model: one single-threaded runtime per worker thread.

use std::io;
use std::sync::Arc;

use tako_rs_core::router::AnyRouter;
use tako_rs_core::router::Mode as RouterMode;
use tako_rs_core::router::Router;

use super::ServerBuilder;
use super::backend::Runtime;
use super::balance::Balancer;
use super::balance::WorkerBalance;
use super::bind::Bound;
use super::error::WorkerError;
use super::error::WorkerErrorKind;
use super::handle::ServerError;
use super::handle::ServerHandle;
use super::handle::Supervisor;
use super::listen::Address;
use super::listen::Spec;
use super::run::Context;
use crate::serve::mode::ServeMode;

/// Thread-per-core settings and listeners on runtime `B`.
pub struct ThreadPerCore<B: Runtime> {
  #[allow(dead_code, reason = "the backend is a type-level choice")]
  backend: B,
  workers: usize,
  pin_to_core: bool,
  balance_connections: bool,
  backlog: i32,
  listeners: Vec<(Spec<B>, Address)>,
}

impl<B: Runtime> ThreadPerCore<B> {
  pub(super) fn new(backend: B) -> Self {
    Self {
      backend,
      workers: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
      pin_to_core: false,
      balance_connections: true,
      backlog: super::BACKLOG,
      listeners: Vec::new(),
    }
  }

  /// Whether connections move between workers; compio on Windows cannot move one, since a
  /// socket stays on the completion port of the worker that accepted it.
  fn balances(&self) -> bool {
    self.balance_connections && cfg!(any(unix, not(feature = "compio")))
  }

  /// One balancer handle per worker when this server balances `bound`'s connections.
  fn balancers(&self, bound: &Bound<B>) -> Vec<Option<WorkerBalance>> {
    let balanced = self.balances()
      && matches!(bound.serve, super::bind::Serve::Http(_))
      && matches!(bound.sockets.first(), Some(super::bind::Socket::Tcp(_)));
    if balanced {
      Balancer::for_workers(self.workers)
        .into_iter()
        .map(Some)
        .collect()
    } else {
      (0..self.workers).map(|_| None).collect()
    }
  }
}

impl<B: Runtime> super::mode::Sealed for ThreadPerCore<B> {
  type Runtime = B;

  fn listeners(&mut self) -> &mut Vec<(Spec<B>, Address)> {
    &mut self.listeners
  }
}

impl<B: Runtime> super::Mode for ThreadPerCore<B> {}

impl<B: Runtime> ServerBuilder<ThreadPerCore<B>> {
  /// Number of worker threads; the number of logical CPUs by default.
  pub fn workers(mut self, workers: usize) -> Self {
    self.mode.workers = workers;
    self
  }

  /// Pins worker N to core N (`affinity` feature). Off by default: a pinned worker cannot leave
  /// a core another pinning process keeps busy, so use it when the server owns the machine.
  pub fn pin_to_core(mut self, pin: bool) -> Self {
    self.mode.pin_to_core = pin;
    self
  }

  /// Listen backlog of every TCP socket, 1024 by default.
  pub fn backlog(mut self, backlog: i32) -> Self {
    self.mode.backlog = backlog;
    self
  }

  /// Hands a connection to the least busy worker when its own is ahead, evening out kernels that
  /// put all `SO_REUSEPORT` connections on one socket. On by default; compio on Windows ignores it.
  pub fn balance_connections(mut self, balance: bool) -> Self {
    self.mode.balance_connections = balance;
    self
  }

  /// Splits the server into its parts, validating the worker settings.
  fn into_parts<M: ServeMode>(
    self,
    router: Router<M>,
  ) -> Result<(ThreadPerCore<B>, super::Prepared<B, M>), ServerError> {
    let Self { mut mode, common } = self;
    let invalid = |message| ServerError::from(io::Error::new(io::ErrorKind::InvalidInput, message));
    if mode.workers == 0 {
      return Err(invalid("workers must be positive"));
    }
    if mode.backlog <= 0 {
      return Err(invalid("backlog must be positive"));
    }
    let listeners = std::mem::take(&mut mode.listeners);
    let workers = mode.workers;
    let prepared = super::prepare(common, listeners, workers, workers, mode.backlog, router)?;
    Ok((mode, prepared))
  }
}

#[cfg(not(feature = "compio"))]
impl ServerBuilder<ThreadPerCore<super::backend::Tokio>> {
  /// Binds every listener, starts the workers, and returns once they run; a local router's
  /// futures stay on the worker that started them.
  ///
  /// # Errors
  ///
  /// An invalid configuration, a router setup failure, or a socket that could not bind.
  pub fn start<M: RouterMode>(self, router: Router<M>) -> Result<ServerHandle, ServerError> {
    match M::into_any(router) {
      AnyRouter::Shared(router) => self.start_with(router),
      #[cfg(local_router)]
      AnyRouter::Local(router) => self.start_with(router),
    }
  }

  /// [`Self::start`], then blocks until Ctrl+C, SIGTERM or a worker failure, and drains.
  ///
  /// # Errors
  ///
  /// A startup error, or the first worker failure.
  pub fn serve<M: RouterMode>(self, router: Router<M>) -> Result<(), ServerError> {
    super::serve_until_signal(self.start(router)?)
  }

  fn start_with<M: ServeMode>(self, router: Router<M>) -> Result<ServerHandle, ServerError> {
    let (mode, super::Prepared { ctx, bound, addrs }) = self.into_parts(router)?;
    if !mode.balances() {
      super::socket::warn_reuseport_platform_once();
    }
    let mut workers = split(bound, mode.workers, |bound| mode.balancers(bound));
    let supervisor = Supervisor::new(mode.workers);
    let drain = ctx.config.drain_timeout;
    let mut threads = Vec::with_capacity(mode.workers);
    for (id, listeners) in workers.drain(..).enumerate() {
      let (ctx, worker_supervisor) = (ctx.clone(), Arc::clone(&supervisor));
      let pin = mode.pin_to_core;
      let run = move || {
        if pin {
          super::affinity::pin_to_core(id);
        }
        worker_tokio(id, listeners, ctx, &worker_supervisor)
      };
      threads.push(spawn_worker(id, run, &supervisor)?);
    }
    let started = supervisor.wait_started();
    tracing::info!("tako listening on {addrs:?} with {} workers", mode.workers);
    let handle = ServerHandle::new(supervisor, addrs, drain, threads);
    started.map(|()| handle)
  }
}

#[cfg(feature = "compio")]
impl ServerBuilder<ThreadPerCore<super::backend::Compio>> {
  /// Binds every listener, starts the workers, and returns once they run; a local router's
  /// futures stay on the worker that started them.
  ///
  /// # Errors
  ///
  /// An invalid configuration, a router setup failure, or a socket that could not bind.
  pub fn start<M: RouterMode>(self, router: Router<M>) -> Result<ServerHandle, ServerError> {
    match M::into_any(router) {
      AnyRouter::Shared(router) => self.start_with(router),
      #[cfg(local_router)]
      AnyRouter::Local(router) => self.start_with(router),
    }
  }

  /// [`Self::start`], then blocks until Ctrl+C, SIGTERM or a worker failure, and drains.
  ///
  /// # Errors
  ///
  /// A startup error, or the first worker failure.
  pub fn serve<M: RouterMode>(self, router: Router<M>) -> Result<(), ServerError> {
    super::serve_until_signal(self.start(router)?)
  }

  fn start_with<M: ServeMode>(self, router: Router<M>) -> Result<ServerHandle, ServerError> {
    let (mode, super::Prepared { ctx, bound, addrs }) = self.into_parts(router)?;
    if !mode.balances() {
      super::socket::warn_reuseport_platform_once();
    }
    let mut workers = split(bound, mode.workers, |bound| mode.balancers(bound));
    let supervisor = Supervisor::new(mode.workers);
    let drain = ctx.config.drain_timeout;
    let mut threads = Vec::with_capacity(mode.workers);
    for (id, listeners) in workers.drain(..).enumerate() {
      let (ctx, worker_supervisor) = (ctx.clone(), Arc::clone(&supervisor));
      let pin = mode.pin_to_core;
      let run = move || {
        if pin {
          super::affinity::pin_to_core(id);
        }
        worker_compio(id, listeners, ctx, &worker_supervisor)
      };
      threads.push(spawn_worker(id, run, &supervisor)?);
    }
    let started = supervisor.wait_started();
    tracing::info!("tako listening on {addrs:?} with {} workers", mode.workers);
    let handle = ServerHandle::new(supervisor, addrs, drain, threads);
    started.map(|()| handle)
  }
}

type WorkerListener<B, X> = (super::bind::Serve<B>, super::bind::Socket, Option<X>);

/// Regroups listener-major sockets into one list per worker; `extra` adds per-worker state.
fn split<B: Runtime, X>(
  bound: Vec<Bound<B>>,
  workers: usize,
  extra: impl Fn(&Bound<B>) -> Vec<Option<X>>,
) -> Vec<Vec<WorkerListener<B, X>>> {
  let mut per_worker = (0..workers).map(|_| Vec::new()).collect::<Vec<_>>();
  for listener in bound {
    let extras = extra(&listener);
    let Bound { serve, sockets } = listener;
    for ((worker, socket), extra) in sockets.into_iter().enumerate().zip(extras) {
      per_worker[worker].push((serve.clone(), socket, extra));
    }
  }
  per_worker
}

/// Starts worker `id`'s thread; a panic is reported as that worker's failure.
fn spawn_worker(
  id: usize,
  run: impl FnOnce() -> Result<(), WorkerError> + Send + 'static,
  supervisor: &Arc<Supervisor>,
) -> Result<std::thread::JoinHandle<()>, ServerError> {
  let reporter = Arc::clone(supervisor);
  let body = move || {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
      .unwrap_or_else(|payload| Err(WorkerError::panic(id, payload.as_ref())));
    reporter.finished(id, outcome);
  };
  std::thread::Builder::new()
    .name(format!("tako-worker-{id}"))
    .spawn(body)
    .map_err(|error| {
      supervisor.stop_all();
      ServerError::from(error)
    })
}

#[cfg(not(feature = "compio"))]
fn worker_tokio<M: ServeMode>(
  id: usize,
  listeners: Vec<WorkerListener<super::backend::Tokio, WorkerBalance>>,
  ctx: Context<M>,
  supervisor: &Arc<Supervisor>,
) -> Result<(), WorkerError> {
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| WorkerError::new(id, WorkerErrorKind::Startup, error))?;
  let local = tokio::task::LocalSet::new();
  local.block_on(&runtime, async move {
    tako_rs_core::rt::enter_worker();
    supervisor.running(id);
    let upgrades = tako_rs_core::server_support::UpgradeSupervisor::new(ctx.upgrades.clone());
    let mut tasks = tokio::task::JoinSet::new();
    for (serve, socket, balance) in listeners {
      let spawn = crate::serve::on_tokio::Spawn::Local;
      let stop = supervisor.stopping();
      let listener = super::run::on_tokio(serve, socket, ctx.clone(), stop, spawn, balance);
      tasks.spawn_local(listener);
    }
    let outcome = drive(id, &mut tasks, supervisor).await;
    upgrades.abort();
    upgrades.join().await;
    outcome
  })
}

/// Waits for every listener task, stopping the others at the first failure; dropping them
/// once the shutdown deadline passed.
#[cfg(not(feature = "compio"))]
async fn drive(
  id: usize,
  tasks: &mut tokio::task::JoinSet<Result<(), tako_rs_core::types::BoxError>>,
  supervisor: &Arc<Supervisor>,
) -> Result<(), WorkerError> {
  let mut failure = None;
  let mut aborted = std::pin::pin!(supervisor.aborted());
  loop {
    tokio::select! {
      joined = tasks.join_next() => match joined {
        None => break,
        Some(Ok(Ok(()))) => {}
        Some(Ok(Err(error))) => {
          failure.get_or_insert_with(|| WorkerError::new(id, WorkerErrorKind::Io, io::Error::other(error)));
          supervisor.stop_all();
        }
        Some(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Some(Err(_)) => {}
      },
      () = &mut aborted => {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        break;
      }
    }
  }
  failure.map_or(Ok(()), Err)
}

#[cfg(feature = "compio")]
fn worker_compio<M: ServeMode>(
  id: usize,
  listeners: Vec<WorkerListener<super::backend::Compio, WorkerBalance>>,
  ctx: Context<M>,
  supervisor: &Arc<Supervisor>,
) -> Result<(), WorkerError> {
  use futures_util::StreamExt;
  use futures_util::future::Either;

  let runtime = compio::runtime::RuntimeBuilder::new()
    .build()
    .map_err(|error| WorkerError::new(id, WorkerErrorKind::Startup, error))?;
  runtime.block_on(async move {
    tako_rs_core::rt::enter_worker();
    supervisor.running(id);
    let upgrades = tako_rs_core::server_support::UpgradeSupervisor::new(ctx.upgrades.clone());
    let mut tasks = futures_util::stream::FuturesUnordered::new();
    for (serve, socket, balance) in listeners {
      let stop = supervisor.stopping();
      let listener = super::run::on_compio(serve, socket, ctx.clone(), stop, balance);
      tasks.push(compio::runtime::spawn(listener));
    }
    let mut failure = None;
    let mut aborted = std::pin::pin!(supervisor.aborted());
    loop {
      match futures_util::future::select(tasks.next(), aborted.as_mut()).await {
        Either::Left((None, _)) => break,
        Either::Left((Some(Ok(Ok(()))), _)) => {}
        Either::Left((Some(Ok(Err(error))), _)) => {
          failure.get_or_insert_with(|| {
            WorkerError::new(id, WorkerErrorKind::Io, io::Error::other(error))
          });
          supervisor.stop_all();
        }
        Either::Left((Some(Err(error)), _)) => error.resume_unwind(),
        Either::Right(_) => {
          for task in std::mem::take(&mut tasks) {
            task.cancel().await;
          }
          break;
        }
      }
    }
    upgrades.abort();
    upgrades.join().await;
    failure.map_or(Ok(()), Err)
  })
}
