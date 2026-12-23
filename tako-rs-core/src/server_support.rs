//! Shared lifecycle primitives for the server crates.

mod conn;
mod date;
mod driver;
mod h1;
#[cfg(feature = "http2")]
mod h2;
mod headers;
mod http;
mod http1_io;
mod lease;
mod shutdown;
mod timer;
mod upgrades;
mod wire;

use std::sync::Arc;

pub use conn::ConnActivity;
pub use conn::ConnCtx;
pub use conn::tcp_service;
pub use date::http_date;
pub use driver::ConnDriver;
pub use driver::Graceful;
pub use h1::H1Options;
pub use h1::serve_h1;
pub use h1::serve_h1_with;
#[cfg(feature = "http2")]
pub use h2::H2Options;
#[cfg(feature = "http2")]
pub use h2::serve_h2;
#[cfg(feature = "http2")]
pub use h2::serve_h2_with;
pub use headers::sanitize_response;
pub use http::dispatch_with_info;
pub use http::http_service;
pub use http::http_service_with_upgrades;
pub use http::respond;
pub use http1_io::Http1Io;
pub use lease::Leased;
pub use shutdown::ShutdownSignal;
pub use timer::ConnectionTimer;
pub use upgrades::UpgradeRegistry;
#[cfg(feature = "ws")]
pub(crate) use upgrades::UpgradeSession;
pub use upgrades::UpgradeSupervisor;

use crate::router::Router;

/// Gives one connection its own handle to the router, so per-request clones bump this count
/// instead of the router's, whose cache line every worker thread would contend on.
#[must_use]
pub fn connection_router(router: &Arc<Router>) -> Arc<Arc<Router>> {
  Arc::new(Arc::clone(router))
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
