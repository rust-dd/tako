//! Compio workers: a completion-based runtime per core, and the listeners they serve.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

#[cfg(feature = "http3")]
use tako_rs_core::router::Local;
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

/// Compio: a completion-based runtime per core, on `io_uring`, IOCP or kqueue.
#[derive(Debug, Clone, Copy, Default)]
pub struct Compio;

pub(crate) type CompioTcpHandler = Arc<
  dyn Fn(compio::net::TcpStream, SocketAddr) -> Pin<Box<dyn Future<Output = io::Result<()>>>>
    + Send
    + Sync,
>;

#[cfg(feature = "udp")]
pub(crate) type CompioUdpHandler = Arc<
  dyn Fn(Vec<u8>, SocketAddr, Arc<compio::net::UdpSocket>) -> Pin<Box<dyn Future<Output = ()>>>
    + Send
    + Sync,
>;

#[cfg(unix)]
pub(crate) type CompioUnixHandler = Arc<
  dyn Fn(
      compio::net::UnixStream,
      tako_rs_core::conn_info::UnixPeerAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>>>>
    + Send
    + Sync,
>;

#[allow(
  private_interfaces,
  private_bounds,
  reason = "sealed: only this crate names, implements or calls it"
)]
impl super::sealed::Sealed for Compio {
  type TcpHandler = CompioTcpHandler;
  #[cfg(feature = "udp")]
  type UdpHandler = CompioUdpHandler;
  #[cfg(unix)]
  type UnixHandler = CompioUnixHandler;
  #[cfg(feature = "http3")]
  type QuicHandler = crate::quic::QuicHandler;

  // On Windows a socket stays on the completion port of the worker that accepted it.
  const MOVES_CONNECTIONS: bool = cfg!(unix);

  #[cfg(all(target_os = "linux", feature = "vsock"))]
  const VSOCK: bool = false;

  fn run_worker<M: ServeMode>(
    id: usize,
    listeners: Vec<WorkerListener<Self, WorkerBalance>>,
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
        let listener = serve_socket(serve, socket, ctx.clone(), stop, balance);
        tasks.push(compio::runtime::spawn(listener));
      }
      if tasks.is_empty() {
        supervisor.stopping().await;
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
}

impl super::Runtime for Compio {}

/// Serves `socket` on compio until `stop` resolves.
async fn serve_socket<M: ServeMode>(
  serve: Serve<Compio>,
  socket: Socket,
  ctx: Context<M>,
  stop: impl Future<Output = ()> + 'static,
  balance: Option<WorkerBalance>,
) -> Result<(), BoxError> {
  use crate::serve::on_compio::HttpServing;
  use crate::serve::on_compio::RawTcp;
  #[cfg(unix)]
  use crate::serve::on_compio::RawUnix;
  #[cfg(unix)]
  use crate::serve::on_compio::UnixSocket;
  use crate::serve::on_compio::accept_loop;

  let config = &ctx.config;
  let http = |protocol| std::rc::Rc::new(HttpServing::new(ctx.service(protocol), config));
  match (serve, socket) {
    (Serve::Http(protocol), Socket::Tcp(listener)) => {
      let listener = compio::net::TcpListener::from_std(listener)?;
      match balance {
        Some(balance) => {
          let listener = crate::server::balance::on_compio::Balanced::new(listener, balance)?;
          accept_loop(listener, http(protocol), config, stop).await
        }
        None => accept_loop(listener, http(protocol), config, stop).await,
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
      accept_loop(listener, http(protocol), config, stop).await
    }
    #[cfg(feature = "http3")]
    (Serve::H3(connections), Socket::Udp(socket)) => {
      let socket = crate::quic::CompioSocket::new(socket)?;
      let app = crate::h3::Http3::new(Arc::clone(&ctx.router), config);
      crate::quic::serve::<_, _, Local>(socket, connections, app, config, stop).await
    }
    #[cfg(feature = "http3")]
    (Serve::Quic(connections, handler), Socket::Udp(socket)) => {
      let socket = crate::quic::CompioSocket::new(socket)?;
      let app = crate::quic::Raw::new(handler, config);
      crate::quic::serve::<_, _, Local>(socket, connections, app, config, stop).await
    }
    (Serve::Tcp(handler), Socket::Tcp(listener)) => {
      let listener = compio::net::TcpListener::from_std(listener)?;
      accept_loop(listener, RawTcp(handler), config, stop).await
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
      accept_loop(listener, RawUnix(handler), config, stop).await
    }
    #[cfg(feature = "udp")]
    (Serve::Udp(handler), Socket::Udp(socket)) => {
      let socket = compio::net::UdpSocket::from_std(socket)?;
      let handler = move |data, peer, socket| handler(data, peer, socket);
      crate::server_udp::run_socket_compio(socket, handler, stop, (**config).clone()).await?;
      Ok(())
    }
    #[allow(
      unreachable_patterns,
      reason = "the socket kinds depend on enabled features"
    )]
    _ => Err(crate::server::run::mismatch()),
  }
}
