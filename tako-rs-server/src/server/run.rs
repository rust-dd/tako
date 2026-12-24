//! Serving one worker's socket of a bound listener, on the worker's runtime.

use std::sync::Arc;

use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::types::BoxError;

use super::backend::Runtime;
use super::bind::Serve;
use super::bind::Socket;
use crate::ServerConfig;
use crate::serve::mode::ServeMode;

/// What every listener of one server shares.
pub(crate) struct Context<M: Mode> {
  pub(crate) router: Arc<Router<M>>,
  pub(crate) config: Arc<ServerConfig>,
  pub(crate) upgrades: UpgradeRegistry,
  /// `h3=":port"` of the server's first HTTP/3 listener, sent by its TLS listeners.
  pub(crate) alt_svc: Option<http::HeaderValue>,
}

impl<M: Mode> Clone for Context<M> {
  fn clone(&self) -> Self {
    Self {
      router: Arc::clone(&self.router),
      config: Arc::clone(&self.config),
      upgrades: self.upgrades.clone(),
      alt_svc: self.alt_svc.clone(),
    }
  }
}

impl<M: Mode> Context<M> {
  fn service(&self, protocol: crate::serve::Protocol) -> crate::serve::Service<M> {
    crate::serve::Service {
      router: Arc::clone(&self.router),
      protocol,
      alt_svc: self.alt_svc.clone(),
      upgrades: UpgradeSupervisor::new(self.upgrades.clone()),
    }
  }
}

impl<B: Runtime> Clone for Serve<B> {
  fn clone(&self) -> Self {
    match self {
      Self::Http(protocol) => Self::Http(protocol.clone()),
      #[cfg(feature = "http3")]
      Self::H3(tls) => Self::H3(Arc::clone(tls)),
      Self::Tcp(handler) => Self::Tcp(handler.clone()),
      #[cfg(feature = "udp")]
      Self::Udp(handler) => Self::Udp(handler.clone()),
      #[cfg(unix)]
      Self::RawUnix(handler) => Self::RawUnix(handler.clone()),
      #[cfg(feature = "http3")]
      Self::Quic(connections, handler) => Self::Quic(Arc::clone(connections), handler.clone()),
    }
  }
}

fn mismatch() -> BoxError {
  "listener and socket kinds do not match".into()
}

#[cfg(feature = "http3")]
pub(super) fn local_h3() -> BoxError {
  "HTTP/3 listeners serve shared routers only".into()
}

/// Serves `socket` on Tokio until `stop` resolves.
#[cfg(not(feature = "compio"))]
pub(crate) async fn on_tokio<M: ServeMode>(
  serve: Serve<super::backend::Tokio>,
  socket: Socket,
  ctx: Context<M>,
  stop: impl std::future::Future<Output = ()> + Send + 'static,
  spawn: crate::serve::on_tokio::Spawn,
  balance: Option<super::balance::WorkerBalance>,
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
          let listener = super::balance::Balanced::new(listener, balance)?;
          accept_loop(listener, http(protocol), config, stop, spawn).await
        }
        None => accept_loop(listener, http(protocol), config, stop, spawn).await,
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
      accept_loop(listener, http(protocol), config, stop, spawn).await
    }
    #[cfg(all(target_os = "linux", feature = "vsock"))]
    (Serve::Http(protocol), Socket::Vsock { cid, port }) => {
      let listener = tokio_vsock::VsockListener::bind(tokio_vsock::VsockAddr::new(cid, port))?;
      accept_loop(listener, http(protocol), config, stop, spawn).await
    }
    #[cfg(all(feature = "http3", not(feature = "webtransport")))]
    (Serve::H3(connections), Socket::Udp(socket)) => {
      let socket = crate::h3::TokioSocket::new(socket)?;
      crate::h3::serve(socket, connections, Arc::clone(&ctx.router), config, stop).await
    }
    #[cfg(feature = "webtransport")]
    (Serve::H3(connections), Socket::Udp(socket)) => {
      let endpoint = crate::server_quic::endpoint_on(socket, connections)?;
      let router = M::shared(&ctx.router).ok_or_else(local_h3)?;
      crate::server_h3::run_endpoint(endpoint, router, Some(stop), (**config).clone()).await
    }
    #[cfg(feature = "http3")]
    (Serve::Quic(connections, handler), Socket::Udp(socket)) => {
      let endpoint = crate::server_quic::endpoint_on(socket, connections)?;
      let handler = move |session| handler(session);
      crate::server_quic::run_endpoint(endpoint, handler, stop, (**config).clone()).await
    }
    (Serve::Tcp(handler), Socket::Tcp(listener)) => {
      let listener = tokio::net::TcpListener::from_std(listener)?;
      accept_loop(listener, RawTcp(handler), config, stop, spawn).await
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
      accept_loop(listener, RawUnix(handler), config, stop, spawn).await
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
    _ => Err(mismatch()),
  }
}

/// Serves `socket` on compio until `stop` resolves.
#[cfg(feature = "compio")]
pub(crate) async fn on_compio<M: ServeMode>(
  serve: Serve<super::backend::Compio>,
  socket: Socket,
  ctx: Context<M>,
  stop: impl std::future::Future<Output = ()> + 'static,
  balance: Option<super::balance::WorkerBalance>,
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
          let listener = super::balance::Balanced::new(listener, balance)?;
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
    #[cfg(all(feature = "http3", not(feature = "webtransport")))]
    (Serve::H3(connections), Socket::Udp(socket)) => {
      let socket = crate::h3::CompioSocket::new(socket)?;
      crate::h3::serve(socket, connections, Arc::clone(&ctx.router), config, stop).await
    }
    #[cfg(feature = "webtransport")]
    (Serve::H3(connections), Socket::Udp(socket)) => {
      let endpoint = crate::server_quic::endpoint_on(socket, connections)?;
      let router = M::shared(&ctx.router).ok_or_else(local_h3)?;
      crate::server_compio::h3::run_endpoint(endpoint, router, stop, (**config).clone()).await
    }
    #[cfg(feature = "http3")]
    (Serve::Quic(connections, handler), Socket::Udp(socket)) => {
      let endpoint = crate::server_quic::endpoint_on(socket, connections)?;
      let handler = move |session| handler(session);
      crate::server_quic::run_endpoint(endpoint, handler, stop, (**config).clone()).await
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
      crate::server_udp::run_socket(socket, handler, stop, (**config).clone()).await?;
      Ok(())
    }
    #[allow(
      unreachable_patterns,
      reason = "the socket kinds depend on enabled features"
    )]
    _ => Err(mismatch()),
  }
}
