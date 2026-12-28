use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::H1Options;
use tako_rs_core::server_support::ShutdownSignal;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::serve_h1;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use crate::protocol::WorkerProtocol;

/// One accepted connection and the worker state it is served with.
pub(crate) struct Conn<S> {
  pub(crate) io: S,
  pub(crate) peer: SocketAddr,
  pub(crate) router: Arc<Router>,
  pub(crate) upgrades: UpgradeRegistry,
  pub(crate) stopping: Arc<ShutdownSignal>,
  pub(crate) header_read_timeout: Option<Duration>,
  pub(crate) worker_id: usize,
}

impl WorkerProtocol {
  pub(crate) async fn serve<S>(&self, conn: Conn<S>)
  where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  {
    match self {
      Self::Http1 => serve_http1(conn).await,
      #[cfg(feature = "http2")]
      Self::H2c => {
        let info = ConnInfo::h2c(conn.peer);
        serve_h2(
          conn.io,
          &conn.router,
          info,
          conn.stopping,
          conn.header_read_timeout,
          conn.worker_id,
        )
        .await;
      }
      #[cfg(feature = "tls")]
      Self::Tls(acceptor) => tls::serve(acceptor.clone(), conn).await,
    }
  }
}

async fn serve_http1<S>(conn: Conn<S>)
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
  let Conn {
    io,
    peer,
    router,
    upgrades,
    stopping,
    header_read_timeout,
    worker_id,
  } = conn;
  let options = h1_options(header_read_timeout, upgrades);
  if let Err(err) = serve_h1(io, &router, ConnInfo::tcp(peer), options, stopping).await {
    tracing::debug!("worker {worker_id}: connection error: {err}");
  }
}

/// A worker's HTTP/1.1 settings; `idle_timeout` comes from the header read timeout.
fn h1_options(idle_timeout: Option<Duration>, upgrades: UpgradeRegistry) -> H1Options {
  H1Options {
    idle_timeout: idle_timeout.filter(|timeout| !timeout.is_zero()),
    upgrades: Some(upgrades),
    ..H1Options::default()
  }
}

/// Serves an HTTP/2 connection on tako's engine.
#[cfg(feature = "http2")]
async fn serve_h2<S>(
  io: S,
  router: &Arc<Router>,
  info: ConnInfo,
  stopping: Arc<ShutdownSignal>,
  idle_timeout: Option<Duration>,
  worker_id: usize,
) where
  S: AsyncRead + AsyncWrite + Unpin,
{
  let options = tako_rs_core::server_support::H2Options {
    idle_timeout: idle_timeout.filter(|timeout| !timeout.is_zero()),
    ..Default::default()
  };
  if let Err(err) =
    tako_rs_core::server_support::serve_h2(io, router, info, options, stopping).await
  {
    tracing::debug!("worker {worker_id}: HTTP/2 connection error: {err}");
  }
}

#[cfg(feature = "tls")]
mod tls;
