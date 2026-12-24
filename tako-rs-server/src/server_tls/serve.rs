use std::future::Future;
use std::sync::Arc;

use tako_rs_core::router::Router;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::types::BoxError;
use tokio::net::TcpListener;
use tokio_rustls::rustls::ServerConfig as RustlsServerConfig;

use crate::ServerConfig;

/// Serves TLS HTTP with a prebuilt rustls config; a given `signal` starts the drain.
pub async fn run_with_config(
  listener: TcpListener,
  router: Router,
  tls_config: Arc<RustlsServerConfig>,
  signal: Option<impl Future<Output = ()> + Send + 'static>,
  config: ServerConfig,
) -> Result<(), BoxError> {
  let stop = async move {
    match signal {
      Some(signal) => signal.await,
      None => std::future::pending().await,
    }
  };
  let protocol = crate::serve::Protocol::Tls(tls_config);
  let upgrades = UpgradeSupervisor::default();
  crate::serve::on_tokio::run(listener, router, protocol, stop, config, upgrades).await
}
