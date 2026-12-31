use std::collections::HashMap;
use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::router::Router;
use tako::server::Http1;
use tako::server::Runtime;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

async fn served_by(stream: &mut TcpStream) -> String {
  stream
    .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
    .await
    .unwrap();
  let mut response = Vec::new();
  let mut chunk = [0; 1024];
  loop {
    let read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut chunk))
      .await
      .unwrap()
      .unwrap();
    assert_ne!(read, 0, "connection closed before the response completed");
    response.extend_from_slice(&chunk[..read]);
    let text = String::from_utf8_lossy(&response);
    if let Some((head, body)) = text.split_once("\r\n\r\n") {
      let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap();
      if body.len() >= length {
        return body[..length].to_string();
      }
    }
  }
}

#[tokio::test]
async fn keep_alive_connections_are_spread_evenly_on_tokio() {
  check(Backend::Tokio).await;
}

#[cfg(feature = "compio")]
#[tokio::test]
async fn keep_alive_connections_are_spread_evenly_on_compio() {
  check(Backend::Compio).await;
}

async fn check(backend: impl Runtime) {
  let mut router = Router::new();
  router.get("/", || async {
    std::thread::current()
      .name()
      .unwrap_or_default()
      .to_string()
  });
  let handle = Server::builder()
    .thread_per_core(backend)
    .workers(4)
    .pin_to_core(false)
    .listen(Http1, "127.0.0.1:0")
    .start(router)
    .unwrap();
  let address = handle.local_addr().unwrap();

  let mut open = Vec::new();
  let mut per_worker = HashMap::<String, usize>::new();
  for _ in 0..8 {
    let mut stream = TcpStream::connect(address).await.unwrap();
    *per_worker.entry(served_by(&mut stream).await).or_default() += 1;
    open.push(stream);
  }
  assert_eq!(per_worker.len(), 4, "{per_worker:?}");
  assert!(
    per_worker.values().all(|&count| count == 2),
    "{per_worker:?}"
  );

  drop(open);
  handle.trigger();
  tokio::task::spawn_blocking(move || handle.wait())
    .await
    .unwrap()
    .unwrap();
}
