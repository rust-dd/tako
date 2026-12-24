#![cfg(not(feature = "compio"))]

use std::time::Duration;

use tako_rs_core::router::Router;
use tako_rs_server::Backend;
use tako_rs_server::Http1;
use tako_rs_server::Server;
use tako_rs_server::ServerConfig;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn header_timeout_waits_for_the_complete_response_and_then_closes_idle_connection() {
  const SIZE: usize = 16 * 1024 * 1024;
  let mut router = Router::new();
  router.get("/", || async { "x".repeat(SIZE) });
  let server = Server::builder()
    .thread_per_core(Backend::Tokio)
    .workers(1)
    .config(ServerConfig {
      header_read_timeout: Some(Duration::from_millis(20)),
      drain_timeout: Duration::from_millis(100),
      ..ServerConfig::default()
    })
    .listen(Http1, "127.0.0.1:0")
    .start(router)
    .unwrap();
  let mut client = tokio::net::TcpStream::connect(server.local_addr().unwrap())
    .await
    .unwrap();
  client
    .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
    .await
    .unwrap();
  let mut head = Vec::new();
  while !head.ends_with(b"\r\n\r\n") {
    head.push(client.read_u8().await.unwrap());
  }
  tokio::time::sleep(Duration::from_millis(100)).await;
  let mut body = Vec::new();
  let read = tokio::time::timeout(Duration::from_secs(3), client.read_to_end(&mut body)).await;
  server.trigger();
  tokio::task::spawn_blocking(move || server.wait())
    .await
    .unwrap()
    .unwrap();
  read.expect("idle connection must still close").unwrap();
  assert_eq!(body.len(), SIZE, "response was truncated before flushing");
}
