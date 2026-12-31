//! The multi-threaded worker model: one work-stealing Tokio runtime shares every listener.

use std::io;
use std::sync::Arc;

use futures_util::FutureExt;
use tako_rs_core::router::Router;
use tako_rs_core::router::Shared;

use super::ServerBuilder;
use super::backend::Tokio;
use super::backend::WorkStealing;
use super::bind::Bound;
use super::error::WorkerError;
use super::error::WorkerErrorKind;
use super::handle::ServerError;
use super::handle::ServerHandle;
use super::listen::Address;
use super::listen::Spec;
use super::run::Context;
use super::supervisor::Supervisor;
use super::supervisor::WorkerRuntime;

/// Multi-threaded settings and listeners; the server runs on its own runtime.
pub struct MultiThreaded<B: WorkStealing> {
  #[allow(dead_code, reason = "the backend is a type-level choice")]
  backend: B,
  worker_threads: Option<usize>,
  backlog: i32,
  listeners: Vec<(Spec<B>, Address)>,
}

/// Multi-threaded listeners that run on the caller's Tokio runtime.
pub struct CurrentRuntime<B: WorkStealing> {
  inner: MultiThreaded<B>,
}

impl<B: WorkStealing> MultiThreaded<B> {
  pub(super) fn new(backend: B) -> Self {
    Self {
      backend,
      worker_threads: None,
      backlog: super::BACKLOG,
      listeners: Vec::new(),
    }
  }
}

impl<B: WorkStealing> super::mode::Sealed for MultiThreaded<B> {
  type Runtime = B;
  type Locality = Shared;

  fn listeners(&mut self) -> &mut Vec<(Spec<B>, Address)> {
    &mut self.listeners
  }
}

impl<B: WorkStealing> super::Mode for MultiThreaded<B> {}

impl<B: WorkStealing> super::mode::Sealed for CurrentRuntime<B> {
  type Runtime = B;
  type Locality = Shared;

  fn listeners(&mut self) -> &mut Vec<(Spec<B>, Address)> {
    &mut self.inner.listeners
  }
}

impl<B: WorkStealing> super::Mode for CurrentRuntime<B> {}

impl<B: WorkStealing> ServerBuilder<MultiThreaded<B>> {
  /// Threads of the server's runtime; Tokio's default, one per CPU, otherwise.
  pub fn worker_threads(mut self, threads: usize) -> Self {
    self.mode.worker_threads = Some(threads);
    self
  }

  /// Listen backlog of every TCP socket, 1024 by default.
  pub fn backlog(mut self, backlog: i32) -> Self {
    self.mode.backlog = backlog;
    self
  }

  /// Runs on the Tokio runtime that calls `start` instead of building one, such as the runtime
  /// of `#[tokio::main]`.
  pub fn on_current_runtime(self) -> ServerBuilder<CurrentRuntime<B>> {
    ServerBuilder {
      mode: CurrentRuntime { inner: self.mode },
      common: self.common,
    }
  }
}

impl ServerBuilder<MultiThreaded<Tokio>> {
  /// Binds every listener and starts the server on a runtime of its own.
  ///
  /// # Errors
  ///
  /// An invalid configuration, a router setup failure, or a socket that could not bind.
  pub fn start(self, router: Router) -> Result<ServerHandle, ServerError> {
    let Self { mut mode, common } = self;
    let listen = std::mem::take(&mut mode.listeners);
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    if let Some(threads) = mode.worker_threads {
      runtime.worker_threads(threads);
    }
    let runtime = runtime.enable_all().thread_name("tako-worker").build()?;
    let threads = runtime.metrics().num_workers();
    let prepared = super::prepare(
      common,
      listen,
      1,
      quic_drivers(threads),
      mode.backlog,
      router,
    );
    let super::Prepared {
      ctx,
      bound,
      listeners,
      notices,
    } = match prepared {
      Ok(prepared) => prepared,
      Err(error) => {
        // Its drop would panic in a caller that is async itself.
        runtime.shutdown_background();
        return Err(error);
      }
    };
    let supervisor = Supervisor::new(1, notices, ctx.config.drain_timeout);
    let runtime = WorkerRuntime::new(runtime, &supervisor);
    let config = Arc::clone(&ctx.config);
    let reporter = Arc::clone(&supervisor);
    let thread = std::thread::Builder::new()
      .name("tako-server".to_owned())
      .spawn(move || {
        let served = std::panic::AssertUnwindSafe(run(bound, ctx, Arc::clone(&reporter)));
        let outcome = runtime
          .block_on(served.catch_unwind())
          .unwrap_or_else(|payload| Err(WorkerError::panic(0, payload.as_ref())));
        drop(runtime);
        reporter.finished(0, outcome);
      })?;
    let handle = ServerHandle::new(supervisor, listeners, &config, vec![thread]).started()?;
    let on = format_args!("{threads} Tokio workers, multi-threaded");
    super::listener::announce(handle.listeners(), on);
    Ok(handle)
  }

  /// [`Self::start`], then blocks until Ctrl+C, SIGTERM or a failure, and drains.
  ///
  /// # Errors
  ///
  /// A startup error, or the first listener failure.
  pub fn serve(self, router: Router) -> Result<(), ServerError> {
    super::serve_until_signal(self.start(router)?)
  }
}

impl ServerBuilder<CurrentRuntime<Tokio>> {
  /// Binds every listener and spawns the server onto the calling Tokio runtime.
  ///
  /// # Errors
  ///
  /// No Tokio runtime is current, an invalid configuration, a router setup failure, or a
  /// socket that could not bind.
  pub fn start(self, router: Router) -> Result<ServerHandle, ServerError> {
    let runtime = tokio::runtime::Handle::try_current()
      .map_err(|_| ServerError::from("`on_current_runtime` needs a running Tokio runtime"))?;
    let Self { mut mode, common } = self;
    let listen = std::mem::take(&mut mode.inner.listeners);
    let threads = quic_drivers(runtime.metrics().num_workers());
    let super::Prepared {
      ctx,
      bound,
      listeners,
      notices,
    } = super::prepare(common, listen, 1, threads, mode.inner.backlog, router)?;
    let supervisor = Supervisor::new(1, notices, ctx.config.drain_timeout);
    let config = Arc::clone(&ctx.config);
    super::listener::announce(&listeners, format_args!("on the current Tokio runtime"));
    let mut report = Report {
      supervisor: Arc::clone(&supervisor),
      outcome: None,
    };
    runtime.spawn(async move {
      let supervisor = Arc::clone(&report.supervisor);
      let served = std::panic::AssertUnwindSafe(run(bound, ctx, supervisor));
      let outcome = served.catch_unwind().await;
      report.outcome =
        Some(outcome.unwrap_or_else(|payload| Err(WorkerError::panic(0, payload.as_ref()))));
    });
    Ok(ServerHandle::new(
      supervisor,
      listeners,
      &config,
      Vec::new(),
    ))
  }

  /// [`Self::start`], then waits for Ctrl+C, SIGTERM or a failure, and drains.
  ///
  /// # Errors
  ///
  /// A startup error, a signal handler that could not install, or the first listener failure.
  pub async fn serve(self, router: Router) -> Result<(), ServerError> {
    self.start(router)?.shutdown_on_signal().await
  }
}

/// Reports on drop how a server on the caller's runtime ended, as that may drop its task.
struct Report {
  supervisor: Arc<Supervisor>,
  outcome: Option<Result<(), WorkerError>>,
}

impl Drop for Report {
  fn drop(&mut self) {
    let outcome = self.outcome.take().unwrap_or_else(|| {
      let dropped = io::Error::other("the runtime of the server was dropped");
      Err(WorkerError::new(
        0,
        WorkerErrorKind::UnexpectedExit,
        dropped,
      ))
    });
    self.supervisor.finished(0, outcome);
  }
}

/// QUIC drivers per HTTP/3 or QUIC listener: one per runtime thread, each on its own socket,
/// as a driver polls its handlers inline. Only Linux spreads datagrams over `SO_REUSEPORT`.
fn quic_drivers(threads: usize) -> usize {
  if cfg!(target_os = "linux") {
    threads.max(1)
  } else {
    1
  }
}

/// Runs one task per listener socket on the current multi-thread runtime until they all
/// stopped.
async fn run(
  bound: Vec<Bound<Tokio>>,
  ctx: Context<Shared>,
  supervisor: Arc<Supervisor>,
) -> Result<(), WorkerError> {
  supervisor.running(0);
  let upgrades = tako_rs_core::server_support::UpgradeSupervisor::new(ctx.upgrades.clone());
  let mut tasks = tokio::task::JoinSet::new();
  for Bound { serve, sockets } in bound {
    for socket in sockets {
      let stop = supervisor.stopping();
      tasks.spawn(super::backend::tokio::serve_socket::<_, Shared>(
        serve.clone(),
        socket,
        ctx.clone(),
        stop,
        None,
      ));
    }
  }
  let mut failure = None;
  let mut aborted = std::pin::pin!(supervisor.aborted());
  loop {
    tokio::select! {
      joined = tasks.join_next() => match joined {
        None => break,
        Some(Ok(Ok(drain))) => supervisor.drained(drain),
        Some(Ok(Err(error))) => {
          failure.get_or_insert_with(|| WorkerError::new(0, WorkerErrorKind::Io, io::Error::other(error)));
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
  upgrades.abort();
  upgrades.join().await;
  failure.map_or(Ok(()), Err)
}
