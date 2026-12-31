//! Tokio workers: a current-thread runtime with a `LocalSet` per core, and the listeners they
//! serve, which the multi-threaded server shares.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Instant;

use tako_rs_core::router::Local;
use tako_rs_core::router::Locality;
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
use crate::server::supervisor::WorkerRuntime;

/// Tokio: a current-thread runtime per core, or one work-stealing runtime.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tokio;

#[allow(
  private_interfaces,
  private_bounds,
  reason = "sealed: only this crate names, implements or calls it"
)]
impl super::sealed::Sealed for Tokio {
  type TcpStream = tokio::net::TcpStream;
  #[cfg(unix)]
  type UnixStream = tokio::net::UnixStream;
  #[cfg(feature = "udp")]
  type UdpSocket = tokio::net::UdpSocket;

  const NAME: &'static str = "Tokio";
  #[cfg(feature = "udp")]
  const SHARES_UDP: bool = true;

  #[cfg(all(target_os = "linux", feature = "vsock"))]
  const VSOCK: bool = true;

  fn run_worker(
    id: usize,
    listeners: Vec<WorkerListener<Self>>,
    upgrades: UpgradeRegistry,
    supervisor: &Arc<Supervisor>,
  ) -> Result<(), WorkerError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .map_err(|error| WorkerError::new(id, WorkerErrorKind::Startup, error))?;
    let runtime = WorkerRuntime::new(runtime, supervisor);
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async move {
      tako_rs_core::rt::enter_worker();
      supervisor.running(id);
      let upgrades = UpgradeSupervisor::new(upgrades);
      let mut tasks = tokio::task::JoinSet::new();
      for listener in listeners {
        let (serve, socket, stop) = (listener.serve, listener.socket, supervisor.stopping());
        let balance = listener.balance;
        match listener.ctx {
          AnyContext::Shared(ctx) => {
            tasks.spawn_local(serve_socket::<_, Local>(serve, socket, ctx, stop, balance))
          }
          #[cfg(local_router)]
          AnyContext::Local(ctx) => {
            tasks.spawn_local(serve_socket::<_, Local>(serve, socket, ctx, stop, balance))
          }
        };
      }
      let outcome = drive(id, &mut tasks, supervisor).await;
      upgrades.abort();
      upgrades.join().await;
      outcome
    })
  }
}

impl super::Runtime for Tokio {}

impl super::WorkStealing for Tokio {}

/// Waits for every listener task, stopping the others at the first failure; dropping them
/// once the shutdown deadline passed.
pub(crate) async fn drive(
  id: usize,
  tasks: &mut tokio::task::JoinSet<Result<Drain, BoxError>>,
  supervisor: &Arc<Supervisor>,
) -> Result<(), WorkerError> {
  // A worker left without a socket, as by an inherited QUIC socket, idles until shutdown.
  if tasks.is_empty() {
    supervisor.stopping().await;
  }
  let mut failure = None;
  let mut aborted = std::pin::pin!(supervisor.aborted());
  loop {
    tokio::select! {
      joined = tasks.join_next() => match joined {
        None => break,
        Some(Ok(Ok(drain))) => supervisor.drained(drain),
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

/// Serves `socket` on Tokio until `stop` resolves; its connections and QUIC driver tasks have
/// locality `L`.
pub(crate) async fn serve_socket<M: ServeMode, L: Locality>(
  serve: Serve<Tokio>,
  socket: Socket,
  ctx: Context<M>,
  stop: impl Future<Output = Instant> + Send + 'static,
  balance: Option<WorkerBalance>,
) -> Result<Drain, BoxError> {
  use crate::serve::HttpServing;
  use crate::serve::on_tokio::RawTcp;
  #[cfg(unix)]
  use crate::serve::on_tokio::RawUnix;
  #[cfg(unix)]
  use crate::serve::on_tokio::UnixSocket;
  use crate::serve::on_tokio::accept_loop;
  use crate::server::balance::on_tokio::Balanced;

  let config = &ctx.config;
  let http = |protocol| Arc::new(HttpServing::new(ctx.service(protocol), config, L::LOCAL));
  match (serve, socket) {
    (Serve::Http(protocol), Socket::Tcp(listener)) => {
      let listener = for_http(listener);
      if let Some(balance) = balance {
        let listener = Balanced::new(listener, balance)?;
        return accept_loop::<L, _, _>(listener, http(protocol), config, stop).await;
      }
      let listener = tokio::net::TcpListener::from_std(listener)?;
      accept_loop::<L, _, _>(listener, http(protocol), config, stop).await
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
      accept_loop::<L, _, _>(listener, http(protocol), config, stop).await
    }
    #[cfg(all(target_os = "linux", feature = "vsock"))]
    (Serve::Http(protocol), Socket::Vsock(socket)) => {
      let listener = tokio_vsock::VsockListener::from(socket);
      accept_loop::<L, _, _>(listener, http(protocol), config, stop).await
    }
    #[cfg(feature = "http3")]
    (Serve::H3(connections), Socket::Quic(socket, seat)) => {
      let socket = crate::quic::TokioSocket::new(socket)?;
      let app = crate::h3::Http3::new(Arc::clone(&ctx.router), config, &ctx.upgrades);
      crate::quic::serve::<_, _, L>(socket, seat, connections, app, config, stop).await
    }
    #[cfg(feature = "http3")]
    (Serve::Quic(connections, handler), Socket::Quic(socket, seat)) => {
      let socket = crate::quic::TokioSocket::new(socket)?;
      let app = crate::quic::Raw::new(handler, config);
      crate::quic::serve::<_, _, L>(socket, seat, connections, app, config, stop).await
    }
    (Serve::Tcp(handler), Socket::Tcp(listener)) => {
      let listener = without_nagle(listener);
      if let Some(balance) = balance {
        let listener = Balanced::new(listener, balance)?;
        return accept_loop::<L, _, _>(listener, RawTcp(handler), config, stop).await;
      }
      let listener = tokio::net::TcpListener::from_std(listener)?;
      accept_loop::<L, _, _>(listener, RawTcp(handler), config, stop).await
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
      accept_loop::<L, _, _>(listener, RawUnix(handler), config, stop).await
    }
    #[cfg(feature = "udp")]
    (Serve::Udp(handler), Socket::Udp(socket)) => {
      let socket = tokio::net::UdpSocket::from_std(socket)?;
      Ok(crate::server_udp::run_socket(socket, handler, stop, config).await?)
    }
    #[allow(
      unreachable_patterns,
      reason = "the socket kinds depend on enabled features"
    )]
    _ => Err(crate::server::run::mismatch()),
  }
}
