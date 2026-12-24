//! Compio TLS HTTP: HTTP/1.1 or HTTP/2 by ALPN on the shared compio accept loop.

use std::future::Future;
use std::sync::Arc;

use compio::net::TcpListener;
use rustls::ServerConfig as RustlsServerConfig;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::types::BoxError;

use crate::ServerConfig;

/// Serves TLS HTTP with a prebuilt rustls config; a given `signal` starts the drain.
pub async fn run_with_config(
  listener: TcpListener,
  router: Router,
  tls_config: Arc<RustlsServerConfig>,
  signal: Option<impl Future<Output = ()>>,
  config: ServerConfig,
) -> Result<(), BoxError> {
  run_supervised(
    listener,
    router,
    tls_config,
    signal,
    config,
    UpgradeSupervisor::default(),
  )
  .await
}

pub(crate) async fn run_supervised(
  listener: TcpListener,
  router: Router,
  tls_config: Arc<RustlsServerConfig>,
  signal: Option<impl Future<Output = ()>>,
  config: ServerConfig,
  upgrades: UpgradeSupervisor,
) -> Result<(), BoxError> {
  let stop = async move {
    match signal {
      Some(signal) => signal.await,
      None => std::future::pending().await,
    }
  };
  let protocol = crate::serve::Protocol::Tls(tls_config);
  crate::serve::on_compio::run(listener, router, protocol, stop, config, upgrades).await
}
