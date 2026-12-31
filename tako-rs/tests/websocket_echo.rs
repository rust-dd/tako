#![cfg(feature = "ws")]

use std::net::SocketAddr;
use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::router::Router;
use tako::server::Http1;
use tako::types::Request;
use tako::ws::WebSocketUpgrade;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

const UPGRADE: &str = "Host: localhost\r\nUpgrade: websocket\r\n\
Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n";
const MASK: [u8; 4] = [9, 8, 7, 6];

fn router() -> Router {
  let mut router = Router::new();
  router.get("/ws", |req: Request| async move {
    WebSocketUpgrade::new(req, |mut ws| async move {
      while let Some(Ok(message)) = ws.recv().await {
        if (message.is_text() || message.is_binary()) && ws.send(message).await.is_err() {
          break;
        }
      }
    })
  });
  router.get("/done", |req: Request| async move {
    WebSocketUpgrade::new(req, |ws| async move { drop(ws) })
  });
  router.get("/panic", |req: Request| async move {
    WebSocketUpgrade::new(req, |ws| async move {
      let _ws = ws;
      panic!("handler failure under test");
    })
  });
  router.get("/lifetime", |req: Request| async move {
    WebSocketUpgrade::new(req, |ws| async move {
      let _ws = ws;
      std::future::pending::<()>().await;
    })
    .max_lifetime(Duration::from_millis(30))
  });
  router.get("/moved", |req: Request| async move {
    WebSocketUpgrade::new(req, |mut ws| async move {
      tako_rs_core::rt::spawn(async move {
        if let Some(Ok(message)) = ws.recv().await {
          ws.send(message).await.unwrap();
        }
      });
    })
  });
  router
}

/// A masked client frame with a payload shorter than 126 bytes.
fn frame(first: u8, payload: &[u8]) -> Vec<u8> {
  let mut frame = vec![first, 0x80 | payload.len() as u8];
  frame.extend_from_slice(&MASK);
  frame.extend(
    payload
      .iter()
      .zip(MASK.iter().cycle())
      .map(|(byte, key)| byte ^ key),
  );
  frame
}

async fn read_exact(stream: &mut TcpStream, len: usize) -> Vec<u8> {
  let mut buf = vec![0; len];
  timeout(Duration::from_secs(2), stream.read_exact(&mut buf))
    .await
    .unwrap()
    .unwrap();
  buf
}

async fn connect(address: SocketAddr, path: &str) -> TcpStream {
  let mut stream = TcpStream::connect(address).await.unwrap();
  let request = format!("GET {path} HTTP/1.1\r\n{UPGRADE}");
  stream.write_all(request.as_bytes()).await.unwrap();
  let mut head = Vec::new();
  while !head.ends_with(b"\r\n\r\n") {
    head.push(read_exact(&mut stream, 1).await[0]);
  }
  assert!(
    head.starts_with(b"HTTP/1.1 101"),
    "{}",
    String::from_utf8_lossy(&head)
  );
  stream
}

async fn exercise(address: SocketAddr) {
  let mut stream = connect(address, "/ws").await;
  stream.write_all(&frame(0x81, b"hello")).await.unwrap();
  assert_eq!(read_exact(&mut stream, 7).await, b"\x81\x05hello");
  stream.write_all(&frame(0x82, &[1, 2, 3])).await.unwrap();
  assert_eq!(read_exact(&mut stream, 5).await, [0x82, 3, 1, 2, 3]);
  stream.write_all(&frame(0x89, b"p")).await.unwrap();
  assert_eq!(read_exact(&mut stream, 3).await, [0x8A, 1, b'p']);

  let batch: Vec<u8> = (0..16u8).flat_map(|i| frame(0x82, &[i])).collect();
  stream.write_all(&batch).await.unwrap();
  let expected: Vec<u8> = (0..16u8).flat_map(|i| [0x82, 1, i]).collect();
  assert_eq!(read_exact(&mut stream, expected.len()).await, expected);

  stream
    .write_all(&frame(0x88, &[0x03, 0xE8, b'b', b'y', b'e']))
    .await
    .unwrap();
  assert_eq!(
    read_exact(&mut stream, 7).await,
    [0x88, 5, 0x03, 0xE8, b'b', b'y', b'e']
  );
  assert_closed(stream).await;

  for (path, code) in [
    ("/done", 1000u16),
    ("/panic", 1011),
    ("/lifetime", 1001),
    ("/moved", 1000),
  ] {
    let mut stream = connect(address, path).await;
    if path == "/moved" {
      stream.write_all(&frame(0x81, b"hello")).await.unwrap();
      assert_eq!(read_exact(&mut stream, 7).await, b"\x81\x05hello");
    }
    let [high, low] = code.to_be_bytes();
    assert_eq!(
      read_exact(&mut stream, 4).await,
      [0x88, 2, high, low],
      "{path}"
    );
    assert_closed(stream).await;
  }
}

async fn assert_closed(mut stream: TcpStream) {
  let mut rest = Vec::new();
  timeout(Duration::from_secs(2), stream.read_to_end(&mut rest))
    .await
    .unwrap()
    .unwrap();
  assert!(rest.is_empty(), "{rest:?}");
}

#[tokio::test]
async fn echoes_on_the_multi_thread_server() {
  let handle = Server::builder()
    .multi_threaded(Backend::Tokio)
    .on_current_runtime()
    .listen(Http1, "127.0.0.1:0")
    .start(router())
    .unwrap();
  exercise(handle.local_addr().unwrap()).await;
  handle.shutdown(Duration::from_secs(10)).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn echoes_on_the_per_thread_server() {
  let handle = Server::builder()
    .thread_per_core(Backend::Tokio)
    .workers(2)
    .pin_to_core(false)
    .listen(Http1, "127.0.0.1:0")
    .start(router())
    .unwrap();
  exercise(handle.local_addr().unwrap()).await;
  handle.trigger();
  tokio::task::spawn_blocking(move || handle.wait())
    .await
    .unwrap()
    .unwrap();
}

#[cfg(feature = "compio")]
#[tokio::test]
async fn echoes_on_the_compio_server() {
  let handle = Server::builder()
    .thread_per_core(Backend::Compio)
    .workers(1)
    .listen(Http1, "127.0.0.1:0")
    .start(router())
    .unwrap();
  exercise(handle.local_addr().unwrap()).await;
  handle.shutdown(Duration::from_secs(10)).await.unwrap();
}
