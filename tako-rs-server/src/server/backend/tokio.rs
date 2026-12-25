//! Tokio workers: a current-thread runtime with a `LocalSet` per core, and the listeners they
//! serve, which the multi-threaded server shares.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use tako_rs_core::router::Local;
use tako_rs_core::router::Locality;
use tako_rs_core::types::BoxError;

use crate::serve::mode::ServeMode;
use crate::server::balance::WorkerBalance;
use crate::server::bind::Serve;
use crate::server::bind::Socket;
use crate::server::error::WorkerError;
use crate::server::error::WorkerErrorKind;
use crate::server::handle::Supervisor;
use crate::server::per_core::WorkerListener;
use crate::server::run::Context;

/// Tokio: a current-thread runtime per core, or one work-stealing runtime.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tokio;

pub(crate) type TokioTcpHandler = Arc<
  dyn Fn(tokio::net::TcpStream, SocketAddr) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>>
    + Send
    + Sync,
>;

#[cfg(feature = "udp")]
pub(crate) type TokioUdpHandler = Arc<
  dyn Fn(Vec<u8>, SocketAddr, Arc<tokio::net::UdpSocket>) -> Pin<Box<dyn Future<Output = ()> + Send>>
    + Send
    + Sync,
>;

#[cfg(unix)]
pub(crate) type TokioUnixHandler = Arc<
  dyn Fn(
      tokio::net::UnixStream,
      tako_rs_core::conn_info::UnixPeerAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>>
    + Send
    + Sync,
>;

#[allow(
  private_interfaces,
  private_bounds,
  reason = "sealed: only this crate names, implements or calls it"
)]
impl super::sealed::Sealed for Tokio {
  type TcpHandler = TokioTcpHandler;
  #[cfg(feature = "udp")]
  type UdpHandler = TokioUdpHandler;
  #[cfg(unix)]
  type UnixHandler = TokioUnixHandler;
  #[cfg(feature = "http3")]
  type QuicHandler = crate::quic::QuicHandler;

  const MOVES_CONNECTIONS: bool = true;

  #[cfg(all(target_os = "linux", feature = "vsock"))]
  const VSOCK: bool = true;

  fn run_worker<M: ServeMode>(
    id: usize,
    listeners: Vec<WorkerListener<Self, WorkerBalance>>,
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
        let stop = supervisor.stopping();
        let listener = serve_socket::<_, Local>(serve, socket, ctx.clone(), stop, balance);
        tasks.spawn_local(listener);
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
async fn drive(
  id: usize,
  tasks: &mut tokio::task::JoinSet<Result<(), BoxError>>,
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

/// Serves `socket` on Tokio until `stop` resolves; its connections and QUIC driver tasks have
/// locality `L`.
pub(crate) async fn serve_socket<M: ServeMode, L: Locality>(
  serve: Serve<Tokio>,
  socket: Socket,
  ctx: Context<M>,
  stop: impl Future<Output = ()> + Send + 'static,
  balance: Option<WorkerBalance>,
) -> Result<(), BoxError> {
  use crate::serve::on_tokio::HttpServing;
  use crate::serve::on_tokio::RawTcp;
  #[cfg(unix)]
  use crate::serve::on_tokio::RawUnix;
  #[cfg(unix)]
  use crate::serve::on_tokio::UnixSocket;
  use crate::serve::on_tokio::accept_loop;

  let config = &ctx.config;
  let http = |protocol| Arc::new(HttpServing::new(ctx.service(protocol), config));
  match (serve, socket) {
    (Serve::Http(protocol), Socket::Tcp(listener)) => {
      let listener = tokio::net::TcpListener::from_std(listener)?;
      match balance {
        Some(balance) => {
          let listener = crate::server::balance::on_tokio::Balanced::new(listener, balance)?;
          accept_loop::<L, _, _>(listener, http(protocol), config, stop).await
        }
        None => accept_loop::<L, _, _>(listener, http(protocol), config, stop).await,
      }
    }
    #[cfg(unix)]
    (
      Serve::Http(protocol),
      Socket::Unix {
        listener,
        path,
        owner,
      },
    ) => {
      let listener = UnixSocket::from_std(listener, path, owner)?;
      accept_loop::<L, _, _>(listener, http(protocol), config, stop).await
    }
    #[cfg(all(target_os = "linux", feature = "vsock"))]
    (Serve::Http(protocol), Socket::Vsock { cid, port }) => {
      let listener = tokio_vsock::VsockListener::bind(tokio_vsock::VsockAddr::new(cid, port))?;
      accept_loop::<L, _, _>(listener, http(protocol), config, stop).await
    }
    #[cfg(feature = "http3")]
    (Serve::H3(connections), Socket::Udp(socket)) => {
      let socket = crate::quic::TokioSocket::new(socket)?;
      let app = crate::h3::Http3::new(Arc::clone(&ctx.router), config);
      crate::quic::serve::<_, _, L>(socket, connections, app, config, stop).await
    }
    #[cfg(feature = "http3")]
    (Serve::Quic(connections, handler), Socket::Udp(socket)) => {
      let socket = crate::quic::TokioSocket::new(socket)?;
      let app = crate::quic::Raw::new(handler, config);
      crate::quic::serve::<_, _, L>(socket, connections, app, config, stop).await
    }
    (Serve::Tcp(handler), Socket::Tcp(listener)) => {
      let listener = tokio::net::TcpListener::from_std(listener)?;
      accept_loop::<L, _, _>(listener, RawTcp(handler), config, stop).await
    }
    #[cfg(unix)]
    (
      Serve::RawUnix(handler),
      Socket::Unix {
        listener,
        path,
        owner,
      },
    ) => {
      let listener = UnixSocket::from_std(listener, path, owner)?;
      accept_loop::<L, _, _>(listener, RawUnix(handler), config, stop).await
    }
    #[cfg(feature = "udp")]
    (Serve::Udp(handler), Socket::Udp(socket)) => {
      let socket = tokio::net::UdpSocket::from_std(socket)?;
      let handler = move |data, peer, socket| handler(data, peer, socket);
      crate::server_udp::run_socket(socket, handler, stop, (**config).clone()).await?;
      Ok(())
    }
    #[allow(
      unreachable_patterns,
      reason = "the socket kinds depend on enabled features"
    )]
    _ => Err(crate::server::run::mismatch()),
  }
}
