use std::future::Future;
use std::sync::Arc;

use tako_rs_core::router::Router;
use tako_rs_core::types::BoxError;

use super::connection::handle_connection;
use crate::ServerConfig;
use crate::quic::BoundEndpoint;
use crate::quic::QuicApp;
use crate::server_quic::on_tokio::accept_loop;

pub(crate) async fn run_endpoint(
  bound: BoundEndpoint<quinn::Endpoint>,
  router: Arc<Router>,
  signal: Option<impl Future<Output = ()> + Send + 'static>,
  config: ServerConfig,
) -> Result<(), BoxError> {
  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;
  let serve = move |conn, remote_addr, shutdown, goaway_grace| {
    let router = router.clone();
    async move {
      if let Err(e) = handle_connection(conn, router, remote_addr, shutdown, goaway_grace).await {
        tracing::error!("HTTP/3 connection error: {e}");
      }
    }
  };
  accept_loop(bound, signal, config, QuicApp::H3, serve).await
}
