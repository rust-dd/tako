//! `Server::builder()` against real TCP sockets.

use std::net::SocketAddr;
use std::time::Duration;

use http::Method;
use http::StatusCode;
use tako::Backend;
use tako::Server;
use tako::ServerConfig;
use tako::ServerHandle;
use tako::router::Router;
use tako::server::Http1;
use tako::types::Request;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

async fn hello(_req: Request) -> &'static str {
  "ok"
}

fn start(router: Router) -> ServerHandle {
  Server::builder()
    .multi_threaded(Backend::Tokio)
    .on_current_runtime()
    .config(ServerConfig::default())
    .listen(Http1, "127.0.0.1:0")
    .start(router)
    .unwrap()
}

async fn fetch_status_line(addr: &SocketAddr) -> String {
  let mut stream = TcpStream::connect(addr).await.unwrap();
  let _ = stream
    .write_all(b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    .await;
  let mut buf = Vec::new();
  let _ = stream.read_to_end(&mut buf).await;
  let txt = String::from_utf8_lossy(&buf).to_string();
  txt.lines().next().unwrap_or("").to_string()
}

#[tokio::test]
async fn server_builder_handles_http_request() {
  let mut router = Router::new();
  router.get("/ping", hello);

  let handle = start(router);
  let addr = handle.local_addr().unwrap();

  let status_line = fetch_status_line(&addr).await;
  assert!(
    status_line.starts_with("HTTP/1.1 200"),
    "status line was {status_line:?}"
  );

  handle.shutdown(Duration::from_secs(10)).await.unwrap();
}

#[tokio::test]
async fn server_builder_propagates_405_with_allow() {
  let mut router = Router::new();
  router.route(Method::GET, "/only-get", hello);

  let handle = start(router);
  let addr = handle.local_addr().unwrap();

  let mut stream = TcpStream::connect(&addr).await.unwrap();
  let _ = stream
    .write_all(
      b"POST /only-get HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
  let mut buf = Vec::new();
  let _ = stream.read_to_end(&mut buf).await;
  let txt = String::from_utf8_lossy(&buf);
  assert!(
    txt.contains(&format!(
      "HTTP/1.1 {}",
      StatusCode::METHOD_NOT_ALLOWED.as_u16()
    )),
    "wanted 405, got: {txt:?}"
  );
  assert!(
    txt.to_ascii_lowercase().contains("allow:"),
    "wanted Allow header, got: {txt:?}"
  );

  handle.shutdown(Duration::from_secs(10)).await.unwrap();
}
