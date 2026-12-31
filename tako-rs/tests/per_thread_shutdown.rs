#![cfg(feature = "ws")]

use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::ServerConfig;
use tako::router::Router;
use tako::server::Http1;
use tako::server::Runtime;
use tako::types::Request;
use tako::ws::WebSocketUpgrade;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn worker_shutdown_sends_websocket_going_away_on_tokio() {
  check(Backend::Tokio).await;
}

#[cfg(feature = "compio")]
#[tokio::test]
async fn worker_shutdown_sends_websocket_going_away_on_compio() {
  check(Backend::Compio).await;
}

async fn check(backend: impl Runtime) {
  let mut router = Router::new();
  router.get("/ws", |request: Request| async move {
    WebSocketUpgrade::new(request, |mut websocket| async move {
      while let Some(Ok(_)) = websocket.recv().await {}
    })
  });
  let handle = Server::builder()
    .thread_per_core(backend)
    .workers(1)
    .config(ServerConfig::default().drain_timeout(Duration::from_millis(100)))
    .listen(Http1, "127.0.0.1:0")
    .start(router)
    .unwrap();
  let address = handle.local_addr().unwrap();

  let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
  client.write_all(b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").await.unwrap();
  let mut head = Vec::new();
  while !head.ends_with(b"\r\n\r\n") {
    head.push(client.read_u8().await.unwrap());
  }
  assert!(head.starts_with(b"HTTP/1.1 101"));

  handle.trigger();
  let mut frames = Vec::new();
  let closed = tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut frames)).await;
  handle.wait().unwrap();
  closed.unwrap().unwrap();
  assert_eq!(frames, [0x88, 2, 0x03, 0xE9]);
}
