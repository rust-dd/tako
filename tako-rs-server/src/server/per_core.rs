//! The thread-per-core worker model: one single-threaded runtime per worker thread.

use std::io;
use std::sync::Arc;

use tako_rs_core::router::AnyRouter;
use tako_rs_core::router::Mode as RouterMode;
use tako_rs_core::router::Router;

use super::ServerBuilder;
use super::backend::Runtime;
use super::balance::Balancer;
use super::balance::FIRST_ACCEPTS;
use super::balance::WorkerBalance;
use super::bind::Bound;
use super::error::WorkerError;
use super::error::WorkerErrorKind;
use super::handle::ServerError;
use super::handle::ServerHandle;
use super::listen::Address;
use super::listen::Spec;
use super::supervisor::Supervisor;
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

  fn balances(&self) -> bool {
    self.balance_connections || FIRST_ACCEPTS
  }

  /// One balancer handle per worker when this server balances `bound`'s connections.
  fn balancers(&self, bound: &Bound<B>) -> Vec<Option<WorkerBalance>> {
    let http = matches!(bound.serve, super::bind::Serve::Http(_));
    let raw_tcp = matches!(bound.serve, super::bind::Serve::Tcp(_));
    let balanced = ((http && self.balances()) || (raw_tcp && FIRST_ACCEPTS))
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
  type Locality = tako_rs_core::router::Local;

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

  /// Hands a connection to the least busy worker when its own has more than an eighth more live
  /// connections, evening out kernels that put all `SO_REUSEPORT` connections on one socket. On
  /// by default, and always on in Windows, where one worker accepts for all.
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
    let (
      mode,
      super::Prepared {
        ctx,
        bound,
        listeners,
        notices,
      },
    ) = self.into_parts(router)?;
    if !mode.balances() {
      super::socket::warn_reuseport_platform_once();
    }
    let mut workers = split(bound, mode.workers, |bound| mode.balancers(bound));
    let supervisor = Supervisor::new(mode.workers, notices, ctx.config.drain_timeout);
    let config = Arc::clone(&ctx.config);
    let mut threads = Vec::with_capacity(mode.workers);
    for (id, sockets) in workers.drain(..).enumerate() {
      let (ctx, worker_supervisor) = (ctx.clone(), Arc::clone(&supervisor));
      let pin = mode.pin_to_core;
      let run = move || {
        if pin {
          super::affinity::pin_to_core(id);
        }
        B::run_worker(id, sockets, ctx, &worker_supervisor)
      };
      threads.extend(spawn_worker(id, run, &supervisor));
    }
    let handle = ServerHandle::new(supervisor, listeners, &config, threads).started()?;
    let on = format_args!("{} {} workers, thread-per-core", mode.workers, B::NAME);
    super::listener::announce(handle.listeners(), on);
    Ok(handle)
  }
}

pub(crate) type WorkerListener<B, X> = (super::bind::Serve<B>, super::bind::Socket, Option<X>);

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

/// Starts worker `id`'s thread; a panic is reported as that worker's failure, and so is a thread
/// the system refused.
fn spawn_worker(
  id: usize,
  run: impl FnOnce() -> Result<(), WorkerError> + Send + 'static,
  supervisor: &Arc<Supervisor>,
) -> Option<std::thread::JoinHandle<()>> {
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
      supervisor.finished(
        id,
        Err(WorkerError::new(id, WorkerErrorKind::Startup, error)),
      );
    })
    .ok()
}
