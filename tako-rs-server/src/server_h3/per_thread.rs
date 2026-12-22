use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::StreamExt;
use quinn::crypto::rustls::QuicServerConfig;
use tako_rs_core::router::Router;
use tako_rs_core::types::BoxError;

use super::run::run_endpoint;
use crate::ServerConfig;
use crate::h3_common::config::transport_config_from;
use crate::h3_common::endpoint::BoundEndpoint;
use crate::h3_common::endpoint::ConnectionConfig;

/// One `SO_REUSEPORT` socket per worker, all bound before any worker starts so the caller
/// sees bind errors; port 0 resolves once and every worker shares the port.
pub(crate) fn bind_sockets(
  addr: &str,
  workers: usize,
) -> std::io::Result<Vec<std::net::UdpSocket>> {
  let addr = addr
    .parse::<SocketAddr>()
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
  if workers == 0 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::InvalidInput,
      "workers must be positive",
    ));
  }
  let first = bind_reuseport(addr)?;
  let shared = first.local_addr()?;
  let mut sockets = vec![first];
  for _ in 1..workers {
    sockets.push(bind_reuseport(shared)?);
  }
  Ok(sockets)
}

fn bind_reuseport(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
  let socket = socket2::Socket::new(
    socket2::Domain::for_address(addr),
    socket2::Type::DGRAM,
    Some(socket2::Protocol::UDP),
  )?;
  #[cfg(unix)]
  socket.set_reuse_port(true)?;
  socket.bind(&addr.into())?;
  Ok(socket.into())
}

/// Runs one QUIC endpoint per socket, each on its own thread and current-thread runtime, so a
/// connection and its requests never leave the thread that received its first packet.
pub(crate) async fn run(
  sockets: Vec<std::net::UdpSocket>,
  router: Router,
  tls_config: Arc<rustls::ServerConfig>,
  signal: impl Future<Output = ()> + Send + 'static,
  config: ServerConfig,
  #[cfg(feature = "http3-qlog")] qlog_dir: Option<std::path::PathBuf>,
) -> Result<(), BoxError> {
  if rustls::crypto::CryptoProvider::get_default().is_none() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
  }
  // Early data requires replay protection, which this server does not provide.
  let mut tls = (*tls_config).clone();
  tls.max_early_data_size = 0;
  let mut server_config =
    quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
  server_config.transport_config(Arc::new(transport_config_from(&config)));

  let router = Arc::new(router);
  let stop = tokio_util::sync::CancellationToken::new();
  let mut workers = Vec::with_capacity(sockets.len());
  for (id, socket) in sockets.into_iter().enumerate() {
    let connections = ConnectionConfig::new(
      server_config.clone(),
      #[cfg(feature = "http3-qlog")]
      qlog_dir.as_deref(),
      #[cfg(feature = "http3-qlog")]
      &config,
    )?;
    let (done, result) = tokio::sync::oneshot::channel();
    let (worker_router, worker_config, worker_stop) =
      (router.clone(), config.clone(), stop.clone());
    let spawned = std::thread::Builder::new()
      .name(format!("tako-h3-{id}"))
      .spawn(move || {
        let outcome = tokio::runtime::Builder::new_current_thread()
          .enable_all()
          .build()
          .map_err(BoxError::from)
          .and_then(|runtime| {
            runtime.block_on(async move {
              let endpoint = quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(connections.base()),
                socket,
                Arc::new(quinn::TokioRuntime),
              )?;
              let bound = BoundEndpoint {
                endpoint,
                connections,
              };
              run_endpoint(
                bound,
                worker_router,
                Some(worker_stop.cancelled_owned()),
                worker_config,
              )
              .await
            })
          });
        let _ = done.send(outcome);
      });
    if let Err(error) = spawned {
      stop.cancel();
      return Err(error.into());
    }
    workers.push(result);
  }

  let mut workers = workers
    .into_iter()
    .collect::<futures_util::stream::FuturesUnordered<_>>();
  let mut outcomes = Vec::with_capacity(workers.len());
  tokio::select! {
    () = signal => {}
    Some(outcome) = workers.next() => outcomes.push(outcome),
  }
  stop.cancel();
  while let Some(outcome) = workers.next().await {
    outcomes.push(outcome);
  }
  outcomes
    .into_iter()
    .try_for_each(|outcome| outcome.unwrap_or_else(|_| Err("HTTP/3 worker thread panicked".into())))
}
