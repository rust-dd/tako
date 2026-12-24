//! Serving one worker's socket of a bound listener, on the worker's runtime.

use std::sync::Arc;

use tako_rs_core::router::Router;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::types::BoxError;

use super::backend::Runtime;
use super::bind::Serve;
use super::bind::Socket;
use crate::ServerConfig;

/// What every listener of one server shares.
#[derive(Clone)]
pub(crate) struct Context {
  pub(crate) router: Arc<Router>,
  pub(crate) config: Arc<ServerConfig>,
  pub(crate) upgrades: UpgradeRegistry,
  /// `h3=":port"` of the server's first HTTP/3 listener, sent by its TLS listeners.
  pub(crate) alt_svc: Option<http::HeaderValue>,
}

impl Context {
  fn upgrades(&self) -> UpgradeSupervisor {
    UpgradeSupervisor::new(self.upgrades.clone())
  }

  fn service(&self, protocol: crate::serve::Protocol) -> crate::serve::Service {
    crate::serve::Service {
      router: Arc::clone(&self.router),
      protocol,
      alt_svc: self.alt_svc.clone(),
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

/// Removes a Unix socket file this server bound, after its listener stopped.
#[cfg(unix)]
fn remove_socket(path: &std::path::Path, owner: bool) {
  if owner && !crate::unix_path::is_abstract_path(path) {
    let _ = std::fs::remove_file(path);
  }
}

fn mismatch() -> BoxError {
  "listener and socket kinds do not match".into()
}

/// Serves `socket` on Tokio until `stop` resolves.
#[cfg(not(feature = "compio"))]
pub(crate) async fn on_tokio(
  serve: Serve<super::backend::Tokio>,
  socket: Socket,
  ctx: Context,
  stop: impl std::future::Future<Output = ()> + Send + 'static,
  spawn: crate::serve::on_tokio::Spawn,
  balance: Option<(usize, super::balance::WorkerBalance)>,
) -> Result<(), BoxError> {
  use crate::serve::on_tokio::accept_loop;

  let config = &ctx.config;
  match (serve, socket) {
    (Serve::Http(protocol), Socket::Tcp(listener)) => {
      let listener = tokio::net::TcpListener::from_std(listener)?;
      let upgrades = ctx.upgrades();
      match balance {
        Some((worker, balance)) => {
          let label = listener.local_addr()?.to_string();
          let listener = super::balance::Balanced {
            listener: Some(listener),
            balance,
            worker,
            label,
          };
          accept_loop(
            listener,
            ctx.service(protocol),
            config,
            stop,
            upgrades,
            spawn,
          )
          .await
        }
        None => {
          accept_loop(
            listener,
            ctx.service(protocol),
            config,
            stop,
            upgrades,
            spawn,
          )
          .await
        }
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
      let listener = crate::serve::on_tokio::UnixSocket::from_std(listener, path, owner)?;
      let upgrades = ctx.upgrades();
      accept_loop(
        listener,
        ctx.service(protocol),
        config,
        stop,
        upgrades,
        spawn,
      )
      .await
    }
    #[cfg(all(target_os = "linux", feature = "vsock"))]
    (Serve::Http(protocol), Socket::Vsock { cid, port }) => {
      let listener = tokio_vsock::VsockListener::bind(tokio_vsock::VsockAddr::new(cid, port))?;
      let upgrades = ctx.upgrades();
      accept_loop(
        listener,
        ctx.service(protocol),
        config,
        stop,
        upgrades,
        spawn,
      )
      .await
    }
    #[cfg(feature = "http3")]
    (Serve::H3(connections), Socket::Udp(socket)) => {
      let endpoint = crate::server_h3::endpoint_on(socket, connections)?;
      let router = Arc::clone(&ctx.router);
      crate::server_h3::run_endpoint(endpoint, router, Some(stop), (**config).clone()).await
    }
    #[cfg(feature = "http3")]
    (Serve::Quic(connections, handler), Socket::Udp(socket)) => {
      let endpoint = crate::server_h3::endpoint_on(socket, connections)?;
      let handler = move |session| handler(session);
      crate::server_quic::run_endpoint(endpoint, handler, stop, (**config).clone()).await
    }
    (Serve::Tcp(handler), Socket::Tcp(listener)) => {
      let listener = tokio::net::TcpListener::from_std(listener)?;
      let handler = move |stream, peer| handler(stream, peer);
      crate::server_tcp::run_listener(listener, handler, stop, (**config).clone()).await?;
      Ok(())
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
      let listener = tokio::net::UnixListener::from_std(listener)?;
      let handler = move |stream, addr: tokio::net::unix::SocketAddr| {
        let peer = tako_rs_core::conn_info::UnixPeerAddr {
          path: addr.as_pathname().map(std::path::Path::to_path_buf),
        };
        handler(stream, peer)
      };
      let served =
        crate::server_unix::run_listener(listener, &path, handler, stop, (**config).clone()).await;
      remove_socket(&path, owner);
      Ok(served?)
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
pub(crate) async fn on_compio(
  serve: Serve<super::backend::Compio>,
  socket: Socket,
  ctx: Context,
  stop: impl std::future::Future<Output = ()> + 'static,
) -> Result<(), BoxError> {
  use crate::serve::on_compio::accept_loop;

  let config = &ctx.config;
  match (serve, socket) {
    (Serve::Http(protocol), Socket::Tcp(listener)) => {
      let listener = compio::net::TcpListener::from_std(listener)?;
      let upgrades = ctx.upgrades();
      accept_loop(listener, ctx.service(protocol), config, stop, upgrades).await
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
      let listener = crate::serve::on_compio::UnixSocket::from_std(listener, path, owner)?;
      let upgrades = ctx.upgrades();
      accept_loop(listener, ctx.service(protocol), config, stop, upgrades).await
    }
    #[cfg(feature = "http3")]
    (Serve::H3(connections), Socket::Udp(socket)) => {
      let endpoint = crate::server_compio::h3::endpoint_on(socket, connections)?;
      let router = Arc::clone(&ctx.router);
      crate::server_compio::h3::run_endpoint(endpoint, router, stop, (**config).clone()).await
    }
    #[cfg(feature = "http3")]
    (Serve::Quic(connections, handler), Socket::Udp(socket)) => {
      let endpoint = crate::server_compio::h3::endpoint_on(socket, connections)?;
      let handler = move |session| handler(session);
      crate::server_quic::run_endpoint(endpoint, handler, stop, (**config).clone()).await
    }
    (Serve::Tcp(handler), Socket::Tcp(listener)) => {
      let listener = compio::net::TcpListener::from_std(listener)?;
      let handler = move |stream, peer| handler(stream, peer);
      crate::server_tcp::run_listener(listener, handler, stop, (**config).clone()).await?;
      Ok(())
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
      let listener = compio::net::UnixListener::from_std(listener)?;
      let handler = move |stream, peer| handler(stream, peer);
      let served =
        crate::server_unix::run_listener(listener, &path, handler, stop, (**config).clone()).await;
      remove_socket(&path, owner);
      Ok(served?)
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
