#![cfg(not(feature = "compio"))]

use tako_rs_core::router::Router;
use tako_rs_server::Http1;
use tako_rs_server::ServerConfig;

#[path = "support/server.rs"]
mod server;

#[tokio::test]
async fn unrepresentable_timeouts_are_rejected_before_http_startup() {
  let cases = [
    (
      "h3_max_idle_timeout",
      ServerConfig {
        h3_max_idle_timeout: Some(std::time::Duration::MAX),
        ..ServerConfig::default()
      },
    ),
    (
      "drain_timeout",
      ServerConfig {
        drain_timeout: std::time::Duration::MAX,
        ..ServerConfig::default()
      },
    ),
  ];

  for (field, config) in cases {
    let result = server::builder()
      .config(config)
      .listen(Http1, "127.0.0.1:0")
      .start(Router::new());

    assert!(result.is_err(), "invalid {field} started HTTP");
  }
}

#[tokio::test]
async fn invalid_connection_limit_is_rejected_before_http_startup() {
  for limit in [0, tokio::sync::Semaphore::MAX_PERMITS + 1] {
    let result = server::builder()
      .config(ServerConfig {
        max_connections: Some(limit),
        ..ServerConfig::default()
      })
      .listen(Http1, "127.0.0.1:0")
      .start(Router::new());

    assert!(
      result.is_err(),
      "invalid max_connections {limit} started HTTP"
    );
  }
}
