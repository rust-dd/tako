use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use tako_rs_core::body::TakoBody;
use tako_rs_core::router::Router;

#[path = "support/server.rs"]
mod server;

fn router() -> Router {
  let mut router = Router::new();
  router.get("/", || async {
    tako::sse::Sse::new(futures_util::stream::iter([Bytes::from_static(b"event")]))
  });
  router
}

async fn client(address: SocketAddr) {
  let stream = tokio::net::TcpStream::connect(address).await.unwrap();
  let (mut sender, connection) =
    hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
      .await
      .unwrap();
  let connection = tokio::spawn(connection);
  for _ in 0..2 {
    let response = sender
      .send_request(
        http::Request::builder()
          .uri("/")
          .header("host", "localhost")
          .body(TakoBody::empty())
          .unwrap(),
      )
      .await
      .unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(
      response.into_body().collect().await.unwrap().to_bytes(),
      "data: event\n\n"
    );
  }
  drop(sender);
  connection.await.unwrap().unwrap();
}

#[tokio::test]
async fn http1_keeps_sse_connections_reusable() {
  let server = server::builder()
    .listen(tako_rs_server::Http1, "127.0.0.1:0")
    .start(router())
    .unwrap();
  tokio::time::timeout(Duration::from_secs(5), client(server.local_addr().unwrap()))
    .await
    .unwrap();
  server.shutdown(Duration::from_secs(10)).await.unwrap();
}
