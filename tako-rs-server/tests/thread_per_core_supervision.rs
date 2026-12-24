use std::net::SocketAddr;
use std::time::Duration;

use tako_rs_core::router::Router;
use tako_rs_server::Backend;
use tako_rs_server::Http1;
use tako_rs_server::Server;
use tako_rs_server::ServerConfig;
use tako_rs_server::ServerConfigError;
use tako_rs_server::ServerError;
use tako_rs_server::ServerHandle;
use tako_rs_server::WorkerState;

#[cfg(not(feature = "compio"))]
const BACKEND: tako_rs_server::Tokio = Backend::Tokio;
#[cfg(feature = "compio")]
const BACKEND: tako_rs_server::Compio = Backend::Compio;

#[tokio::test]
async fn clean_shutdown_stops_and_joins_every_worker() {
  let handle = Server::builder()
    .thread_per_core(BACKEND)
    .workers(2)
    .listen(Http1, "127.0.0.1:0")
    .start(Router::new())
    .unwrap();
  assert_eq!(handle.workers(), [WorkerState::Running; 2]);

  handle.trigger();
  tokio::time::timeout(Duration::from_secs(2), handle.result())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(handle.workers(), [WorkerState::Stopped; 2]);
  handle.wait().unwrap();
}

#[test]
fn every_bind_failing_reports_an_error_instead_of_waiting_forever() {
  let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  let address = occupied.local_addr().unwrap();

  #[cfg(not(feature = "compio"))]
  let attempts = [false, true].map(|balance| start_balanced(address, balance));
  #[cfg(feature = "compio")]
  let attempts = [start_balanced(address)];
  for attempt in attempts {
    let error = attempt.unwrap_err();
    assert_eq!(
      error.downcast_ref::<std::io::Error>().unwrap().kind(),
      std::io::ErrorKind::AddrInUse,
      "{error}"
    );
  }
}

#[cfg(not(feature = "compio"))]
fn start_balanced(address: SocketAddr, balance: bool) -> Result<ServerHandle, ServerError> {
  Server::builder()
    .thread_per_core(BACKEND)
    .workers(2)
    .balance_connections(balance)
    .listen(Http1, address)
    .start(Router::new())
}

#[cfg(feature = "compio")]
fn start_balanced(address: SocketAddr) -> Result<ServerHandle, ServerError> {
  Server::builder()
    .thread_per_core(BACKEND)
    .workers(2)
    .listen(Http1, address)
    .start(Router::new())
}

#[test]
fn invalid_configuration_fails_before_workers_are_spawned() {
  let invalid = [
    (
      "max_connections",
      ServerConfig {
        max_connections: Some(tokio::sync::Semaphore::MAX_PERMITS + 1),
        ..ServerConfig::default()
      },
    ),
    (
      "drain_timeout",
      ServerConfig {
        drain_timeout: Duration::MAX,
        ..ServerConfig::default()
      },
    ),
    (
      "header_read_timeout",
      ServerConfig {
        header_read_timeout: Some(Duration::MAX),
        ..ServerConfig::default()
      },
    ),
  ];

  for (field, config) in invalid {
    let error = Server::builder()
      .thread_per_core(BACKEND)
      .config(config)
      .listen(Http1, "127.0.0.1:0")
      .start(Router::new())
      .unwrap_err();
    assert_eq!(
      error.downcast_ref::<ServerConfigError>().unwrap().field(),
      field
    );
  }

  let error = Server::builder()
    .thread_per_core(BACKEND)
    .backlog(-1)
    .listen(Http1, "127.0.0.1:0")
    .start(Router::new())
    .unwrap_err();
  assert!(error.to_string().contains("backlog"), "{error}");
}
