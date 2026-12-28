#![cfg(all(feature = "ws", not(feature = "compio")))]

use std::net::SocketAddr;
use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::ServerConfig;
use tako::router::Router;
use tako::server::Http1;
use tako::types::Request;
use tako::ws::Message;
use tako::ws::WebSocketUpgrade;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

const UPGRADE: &[u8] = b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\
Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n";

fn router() -> Router {
  let mut router = Router::new();
  router.get("/", || async { "ok" });
  router.get("/ws", |req: Request| async move {
    WebSocketUpgrade::new(req, |mut ws| async move {
      let worker = std::thread::current()
        .name()
        .unwrap_or_default()
        .to_string();
      if ws.send(Message::text(worker)).await.is_ok() {
        while let Some(Ok(_)) = ws.recv().await {}
      }
    })
  });
  router
}

async fn read_some(stream: &mut TcpStream, into: &mut Vec<u8>) {
  let mut chunk = [0; 512];
  let read = timeout(Duration::from_secs(2), stream.read(&mut chunk))
    .await
    .unwrap()
    .unwrap();
  assert_ne!(read, 0, "connection closed early");
  into.extend_from_slice(&chunk[..read]);
}

/// Upgrades a connection and returns it with the worker named in the first frame.
async fn open_websocket(address: SocketAddr) -> (TcpStream, String) {
  let mut stream = TcpStream::connect(address).await.unwrap();
  stream.write_all(UPGRADE).await.unwrap();
  let mut received = Vec::new();
  let head_end = loop {
    read_some(&mut stream, &mut received).await;
    if let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") {
      break end + 4;
    }
  };
  assert!(
    received.starts_with(b"HTTP/1.1 101"),
    "{}",
    String::from_utf8_lossy(&received)
  );
  let mut frame = received.split_off(head_end);
  while frame.len() < 2 || frame.len() < 2 + usize::from(frame[1]) {
    read_some(&mut stream, &mut frame).await;
  }
  assert_eq!(frame[0], 0x81, "expected an unfragmented text frame");
  let worker = String::from_utf8(frame[2..2 + usize::from(frame[1])].to_vec()).unwrap();
  (stream, worker)
}

async fn answers_within(stream: &mut TcpStream, wait: Duration) -> bool {
  let mut byte = [0; 1];
  matches!(timeout(wait, stream.read(&mut byte)).await, Ok(Ok(1)))
}

async fn assert_websocket_holds_the_only_slot(address: SocketAddr) {
  let (websocket, _) = open_websocket(address).await;
  let mut second = TcpStream::connect(address).await.unwrap();
  second
    .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
    .await
    .unwrap();
  assert!(
    !answers_within(&mut second, Duration::from_millis(300)).await,
    "served while the WebSocket held the only connection slot"
  );
  drop(websocket);
  assert!(
    answers_within(&mut second, Duration::from_secs(2)).await,
    "not served after the WebSocket closed"
  );
}

#[tokio::test]
async fn websockets_count_against_max_connections() {
  let handle = Server::builder()
    .multi_threaded(Backend::Tokio)
    .on_current_runtime()
    .config(ServerConfig {
      max_connections: Some(1),
      ..ServerConfig::default()
    })
    .listen(Http1, "127.0.0.1:0")
    .start(router())
    .unwrap();
  assert_websocket_holds_the_only_slot(handle.local_addr().unwrap()).await;
  handle.shutdown(Duration::from_secs(1)).await;
}

#[cfg(unix)]
mod per_thread {
  use std::collections::HashMap;

  use tako::Backend;
  use tako::Server;
  use tako::ServerConfig;
  use tako::ServerHandle;
  use tako::server::Http1;

  use super::assert_websocket_holds_the_only_slot;
  use super::open_websocket;
  use super::router;

  fn start(workers: usize, max_connections: Option<usize>) -> ServerHandle {
    Server::builder()
      .thread_per_core(Backend::Tokio)
      .workers(workers)
      .pin_to_core(false)
      .config(ServerConfig {
        max_connections,
        ..ServerConfig::default()
      })
      .listen(Http1, "127.0.0.1:0")
      .start(router())
      .unwrap()
  }

  async fn stop(handle: ServerHandle) {
    handle.trigger();
    tokio::task::spawn_blocking(move || handle.wait())
      .await
      .unwrap()
      .unwrap();
  }

  #[tokio::test]
  async fn websockets_count_against_max_connections() {
    let handle = start(1, Some(1));

    assert_websocket_holds_the_only_slot(handle.local_addr().unwrap()).await;

    stop(handle).await;
  }

  #[tokio::test]
  async fn websockets_are_spread_evenly_across_workers() {
    let handle = start(4, None);
    let address = handle.local_addr().unwrap();

    let mut open = Vec::new();
    let mut per_worker = HashMap::<String, usize>::new();
    for _ in 0..8 {
      let (stream, worker) = open_websocket(address).await;
      *per_worker.entry(worker).or_default() += 1;
      open.push(stream);
    }
    assert_eq!(per_worker.len(), 4, "{per_worker:?}");
    assert!(
      per_worker.values().all(|&count| count == 2),
      "{per_worker:?}"
    );

    drop(open);
    stop(handle).await;
  }
}
