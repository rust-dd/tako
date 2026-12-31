//! HTTP/1.1 and HTTP/2 connections, and how a shutdown ends them. What answers the requests is
//! up to the caller.

#[doc(hidden)]
pub mod buffers;
mod date;
mod drain;
mod graceful;
mod h1;
#[cfg(feature = "http2")]
mod h2;
mod headers;
mod lease;
mod request;
mod shutdown;
mod upgrades;
mod wire;

use std::sync::Arc;

pub use date::http_date;
pub use drain::DrainSignal;
#[cfg(feature = "http2")]
use futures_util::future::Either;
pub use graceful::Graceful;
pub use h1::H1Options;
pub use h1::SendFile;
pub use h1::SocketCalls;
#[cfg(feature = "http2")]
pub use h2::H2Options;
pub use headers::sanitize_response;
pub use lease::Leased;
pub use request::build as build_request;
pub use shutdown::ShutdownSignal;
pub use shutdown::Stage;
pub use shutdown::Watch;
pub use upgrades::UpgradeRegistry;
pub use upgrades::UpgradeSession;
pub use upgrades::UpgradeSupervisor;
pub use wire::Linger;
pub use wire::STALLED;
pub use wire::Writer;

/// How many files the process may have open, sockets included; known on Linux only.
pub fn open_file_limit() -> Option<u64> {
  #[cfg(target_os = "linux")]
  let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
  #[cfg(not(target_os = "linux"))]
  let limit = None;
  limit
}

/// What a connection speaks, with its settings.
#[derive(Clone)]
pub enum Http {
  Http1(H1Options),
  #[cfg(feature = "http2")]
  Http2(H2Options),
}

/// Serves one connection until it closes, upgrades, or `stopping` drains it; `start` answers each
/// request. Timers run on the calling thread's runtime, Tokio or compio.
///
/// ```no_run
/// # use std::sync::Arc;
/// # use tako_rs_io::body::TakoBody;
/// # use tako_rs_io::conn::{Http, H1Options, ShutdownSignal, SocketCalls, serve_connection};
/// # use tako_rs_io::types::{Request, Response};
/// # async fn run(io: tokio::net::TcpStream) -> std::io::Result<()> {
/// let start = |req: Request| async move { Response::new(TakoBody::from(req.uri().path())) };
/// let stopping = Arc::new(ShutdownSignal::default());
/// let http = Http::Http1(H1Options::default());
/// serve_connection(io, SocketCalls::default(), http, stopping, start).await
/// # }
/// ```
///
/// # Errors
///
/// The socket's I/O error, if reading or writing failed.
pub fn serve_connection<S, M, F>(
  io: S,
  calls: SocketCalls<S>,
  http: Http,
  stopping: Arc<ShutdownSignal>,
  start: M,
) -> impl std::future::Future<Output = std::io::Result<()>>
where
  S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
  M: FnMut(crate::types::Request) -> F + Unpin,
  F: std::future::Future<Output = crate::types::Response>,
{
  #[cfg(feature = "http2")]
  match http {
    Http::Http1(options) => Either::Left(h1::serve(io, calls, options, stopping, start)),
    // Boxed, or every HTTP/1.1 connection's task would be the size of HTTP/2's state.
    Http::Http2(options) => Either::Right({
      let reset = calls.reset_on_drop;
      Box::pin(h2::serve(io, reset, options, stopping, start))
    }),
  }
  #[cfg(not(feature = "http2"))]
  {
    let Http::Http1(options) = http;
    h1::serve(io, calls, options, stopping, start)
  }
}

/// Waits for Ctrl+C or, on Unix, SIGTERM, using a dedicated signal driver
/// when called outside Tokio.
pub async fn shutdown_signal() -> std::io::Result<()> {
  if tokio::runtime::Handle::try_current().is_ok() {
    return wait_for_os_signal().await;
  }
  let (mut sender, receiver) = tokio::sync::oneshot::channel();
  std::thread::Builder::new()
    .name("tako-signals".into())
    .spawn(move || {
      let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|runtime| {
          runtime.block_on(async {
            tokio::select! {
              result = wait_for_os_signal() => Some(result),
              () = sender.closed() => None,
            }
          })
        });
      match result {
        Ok(Some(result)) => {
          let _ = sender.send(result);
        }
        Err(error) => {
          let _ = sender.send(Err(error));
        }
        Ok(None) => {}
      }
    })?;
  receiver
    .await
    .map_err(|_| std::io::Error::other("signal driver stopped"))?
}

async fn wait_for_os_signal() -> std::io::Result<()> {
  #[cfg(unix)]
  {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
      result = tokio::signal::ctrl_c() => result,
      _ = terminate.recv() => Ok(()),
    }
  }
  #[cfg(not(unix))]
  tokio::signal::ctrl_c().await
}
