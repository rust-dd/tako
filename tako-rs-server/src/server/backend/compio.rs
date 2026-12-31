//! Compio workers: a completion-based runtime per core, and the listeners they serve.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

#[cfg(feature = "http3")]
use tako_rs_core::router::Local;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::types::BoxError;

use crate::serve::mode::ServeMode;
use crate::server::balance::WorkerBalance;
use crate::server::bind::Serve;
use crate::server::bind::Socket;
use crate::server::error::WorkerError;
use crate::server::error::WorkerErrorKind;
use crate::server::per_core::WorkerListener;
use crate::server::run::AnyContext;
use crate::server::run::Context;
use crate::server::socket::for_http;
use crate::server::socket::without_nagle;
use crate::server::supervisor::Drain;
use crate::server::supervisor::Supervisor;

/// Windows reports a cancelled operation at once; the rest is margin.
const CANCELLED: Duration = Duration::from_millis(10);

/// Compio: a completion-based runtime per core, on `io_uring`, IOCP or kqueue.
#[derive(Debug, Clone, Copy, Default)]
pub struct Compio;

#[allow(
  private_interfaces,
  private_bounds,
  reason = "sealed: only this crate names, implements or calls it"
)]
impl super::sealed::Sealed for Compio {
  type TcpStream = compio::net::TcpStream;
  #[cfg(unix)]
  type UnixStream = compio::net::UnixStream;
  #[cfg(feature = "udp")]
  type UdpSocket = compio::net::UdpSocket;

  const NAME: &'static str = "Compio";
  // Windows binds a socket, with all its copies, to one completion port for good.
  #[cfg(feature = "udp")]
  const SHARES_UDP: bool = cfg!(unix);

  #[cfg(all(target_os = "linux", feature = "vsock"))]
  const VSOCK: bool = false;

  fn run_worker(
    id: usize,
    listeners: Vec<WorkerListener<Self>>,
    upgrades: UpgradeRegistry,
    supervisor: &Arc<Supervisor>,
  ) -> Result<(), WorkerError> {
    use futures_util::StreamExt;
    use futures_util::future::Either;

    let runtime = compio::runtime::RuntimeBuilder::new()
      .build()
      .map_err(|error| WorkerError::new(id, WorkerErrorKind::Startup, name_io_uring(error)))?;
    if cfg!(target_os = "linux") && id == 0 && runtime.driver_type().is_polling() {
      tracing::info!("io_uring is not available here; Compio runs on epoll");
    }
    runtime.block_on(async move {
      tako_rs_core::rt::enter_worker();
      supervisor.running(id);
      let upgrades = UpgradeSupervisor::new(upgrades);
      let mut tasks = futures_util::stream::FuturesUnordered::new();
      for listener in listeners {
        let (serve, socket, stop) = (listener.serve, listener.socket, supervisor.stopping());
        let balance = listener.balance;
        tasks.push(match listener.ctx {
          AnyContext::Shared(ctx) => {
            compio::runtime::spawn(serve_socket(serve, socket, ctx, stop, balance))
          }
          #[cfg(local_router)]
          AnyContext::Local(ctx) => {
            compio::runtime::spawn(serve_socket(serve, socket, ctx, stop, balance))
          }
        });
      }
      if tasks.is_empty() {
        supervisor.stopping().await;
      }
      let mut failure = None;
      let mut aborted = std::pin::pin!(supervisor.aborted());
      loop {
        match futures_util::future::select(tasks.next(), aborted.as_mut()).await {
          Either::Left((None, _)) => break,
          Either::Left((Some(Ok(Ok(drain))), _)) => supervisor.drained(drain),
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
      if cfg!(windows) {
        // A cancelled operation holds its socket until the driver takes this report, and compio
        // drops the driver without doing so. The socket would then stay open.
        compio::time::sleep(CANCELLED).await;
      }
      failure.map_or(Ok(()), Err)
    })
  }
}

impl super::Runtime for Compio {}

/// The system's own errors, such as "Operation not permitted", do not name `io_uring`.
fn name_io_uring(error: io::Error) -> io::Error {
  use io::ErrorKind::OutOfMemory;
  use io::ErrorKind::PermissionDenied;
  use io::ErrorKind::Unsupported;

  if !cfg!(target_os = "linux") {
    return error;
  }
  let hint = match error.kind() {
    PermissionDenied | Unsupported => {
      "allow it, or enable the `polling` feature of `compio` to run on epoll"
    }
    // Since Linux 6.14 the ring of each worker counts as locked memory of the user.
    OutOfMemory => "raise the user's limit of locked memory (`ulimit -l`), or start fewer workers",
    _ => return error,
  };
  io::Error::new(
    error.kind(),
    format!("this system refuses io_uring ({error}); {hint}"),
  )
}

/// Serves `socket` on compio until `stop` resolves.
async fn serve_socket<M: ServeMode>(
  serve: Serve<Compio>,
  socket: Socket,
  ctx: Context<M>,
  stop: impl Future<Output = Instant> + 'static,
  balance: Option<WorkerBalance>,
) -> Result<Drain, BoxError> {
  use crate::serve::HttpServing;
  use crate::serve::on_compio::RawTcp;
  #[cfg(unix)]
  use crate::serve::on_compio::RawUnix;
  #[cfg(unix)]
  use crate::serve::on_compio::UnixSocket;
  use crate::serve::on_compio::accept_loop;
  use crate::server::balance::on_compio::Balanced;

  let config = &ctx.config;
  let http = |protocol| std::rc::Rc::new(HttpServing::new(ctx.service(protocol), config, true));
  match (serve, socket) {
    (Serve::Http(protocol), Socket::Tcp(listener)) => {
      let listener = for_http(listener);
      if let Some(balance) = balance {
        let listener = Balanced::new(listener, balance)?;
        return accept_loop(listener, http(protocol), config, stop).await;
      }
      let listener = compio::net::TcpListener::from_std(listener)?;
      accept_loop(listener, http(protocol), config, stop).await
    }
    #[cfg(unix)]
    (
      Serve::Http(protocol),
      Socket::Unix {
        file,
        listener,
        path,
      },
    ) => {
      let listener = UnixSocket::from_std(file, listener, path)?;
      accept_loop(listener, http(protocol), config, stop).await
    }
    #[cfg(feature = "http3")]
    (Serve::H3(connections), Socket::Quic(socket, seat)) => {
      let socket = crate::quic::CompioSocket::new(socket)?;
      let app = crate::h3::Http3::new(Arc::clone(&ctx.router), config, &ctx.upgrades);
      crate::quic::serve::<_, _, Local>(socket, seat, connections, app, config, stop).await
    }
    #[cfg(feature = "http3")]
    (Serve::Quic(connections, handler), Socket::Quic(socket, seat)) => {
      let socket = crate::quic::CompioSocket::new(socket)?;
      let app = crate::quic::Raw::new(handler, config);
      crate::quic::serve::<_, _, Local>(socket, seat, connections, app, config, stop).await
    }
    (Serve::Tcp(handler), Socket::Tcp(listener)) => {
      let listener = without_nagle(listener);
      if let Some(balance) = balance {
        let listener = Balanced::new(listener, balance)?;
        return accept_loop(listener, RawTcp(handler), config, stop).await;
      }
      let listener = compio::net::TcpListener::from_std(listener)?;
      accept_loop(listener, RawTcp(handler), config, stop).await
    }
    #[cfg(unix)]
    (
      Serve::RawUnix(handler),
      Socket::Unix {
        file,
        listener,
        path,
      },
    ) => {
      let listener = UnixSocket::from_std(file, listener, path)?;
      accept_loop(listener, RawUnix(handler), config, stop).await
    }
    #[cfg(feature = "udp")]
    (Serve::Udp(handler), Socket::Udp(socket)) => {
      let socket = compio::net::UdpSocket::from_std(socket)?;
      Ok(crate::server_udp::run_socket_compio(socket, handler, stop, config).await?)
    }
    #[allow(
      unreachable_patterns,
      reason = "the socket kinds depend on enabled features"
    )]
    _ => Err(crate::server::run::mismatch()),
  }
}
