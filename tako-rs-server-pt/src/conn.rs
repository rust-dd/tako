use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::ConnCtx;
use tako_rs_core::server_support::ConnDriver;
use tako_rs_core::server_support::Http1Io;
use tako_rs_core::server_support::ShutdownSignal;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::tcp_service;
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
        let info = tako_rs_core::conn_info::ConnInfo::h2c(conn.peer);
        h2::serve(conn, info).await;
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
  let ctx = Rc::new(ConnCtx::new(router, peer).with_upgrades(upgrades));
  let io = Http1Io::new(TokioIo::new(io), Arc::clone(&ctx.activity));
  let mut http = http1::Builder::new();
  http.keep_alive(true);
  http.pipeline_flush(true);
  let conn = http
    .serve_connection(io, tcp_service(Rc::clone(&ctx)))
    .with_upgrades();
  let driven = ConnDriver::new(
    conn,
    http1::UpgradeableConnection::graceful_shutdown,
    stopping,
    ctx,
    header_read_timeout,
  );
  match driven.await {
    Some(Err(err)) if err.is_incomplete_message() => {
      tracing::debug!("worker {worker_id}: client disconnected mid-message: {err}");
    }
    Some(Err(err)) => tracing::error!("worker {worker_id}: connection error: {err}"),
    Some(Ok(())) => {}
    None => tracing::debug!("worker {worker_id}: closed {peer} at the header deadline"),
  }
}

#[cfg(feature = "http2")]
mod h2 {
  use std::future::Future;
  use std::rc::Rc;

  use hyper::server::conn::http2;
  use hyper_util::rt::TokioIo;
  use hyper_util::rt::TokioTimer;
  use tako_rs_core::conn_info::ConnInfo;
  use tako_rs_core::server_support::ConnCtx;
  use tako_rs_core::server_support::ConnDriver;
  use tako_rs_core::server_support::http_service;
  use tokio::io::AsyncRead;
  use tokio::io::AsyncWrite;

  use super::Conn;

  /// Runs HTTP/2 streams on the worker that owns their connection.
  #[derive(Clone, Copy)]
  struct LocalExec;

  impl<F> hyper::rt::Executor<F> for LocalExec
  where
    F: Future + 'static,
    F::Output: 'static,
  {
    fn execute(&self, future: F) {
      tokio::task::spawn_local(future);
    }
  }

  pub(super) async fn serve<S>(conn: Conn<S>, info: ConnInfo)
  where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  {
    let ctx = Rc::new(ConnCtx::new(conn.router.clone(), conn.peer));
    let mut h2 = http2::Builder::new(LocalExec);
    // The multi-thread `Server`'s HTTP/2 defaults.
    h2.timer(TokioTimer::new())
      .max_concurrent_streams(100)
      .max_header_list_size(16 * 1024)
      .max_send_buf_size(1024 * 1024)
      .max_pending_accept_reset_streams(50);
    let connection = h2.serve_connection(TokioIo::new(conn.io), http_service(conn.router, info));
    let driven = ConnDriver::new(
      connection,
      http2::Connection::graceful_shutdown,
      conn.stopping,
      ctx,
      None,
    );
    if let Some(Err(err)) = driven.await {
      tracing::debug!("worker {}: HTTP/2 connection error: {err}", conn.worker_id);
    }
  }
}

#[cfg(feature = "tls")]
mod tls;
