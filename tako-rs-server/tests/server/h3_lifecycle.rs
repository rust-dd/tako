#![cfg(feature = "http3")]

use std::sync::Arc;
use std::time::Duration;

use bytes::Buf;
use bytes::Bytes;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::router::Router;
use tako_rs_core::types::Request;
use tako_rs_server::H3;
use tako_rs_server::ServerConfig;

#[tokio::test]
async fn h3_streams_data_and_trailers_and_cancels_pending_requests() {
  tokio::time::timeout(Duration::from_secs(5), exercise_h3())
    .await
    .expect("HTTP/3 lifecycle timed out");
}

async fn exercise_h3() {
  let (certificate, tls) = super::tls::identity();
  let marker = Arc::new(());
  let started = Arc::new(tokio::sync::Notify::new());
  let handler_marker = marker.clone();
  let handler_started = started.clone();
  let mut router = Router::new();
  router.post(
    "/echo",
    |request: Request| async move { request.into_body() },
  );
  router.get("/transport", |request: Request| async move {
    let info = request.extensions().get::<ConnInfo>().unwrap();
    format!("{:?}", info.transport)
  });
  router.get("/pending", move || {
    let marker = handler_marker.clone();
    let started = handler_started.clone();
    async move {
      started.notify_one();
      std::future::pending::<()>().await;
      drop(marker);
      "done"
    }
  });
  let handle = crate::builder()
    .config(
      ServerConfig::default()
        .drain_timeout(Duration::from_millis(100))
        .h3_goaway_grace(Duration::from_millis(20)),
    )
    .listen(H3(tls), "127.0.0.1:0")
    .start(router)
    .unwrap();
  let mut client = super::h3::Client::new(handle.local_addr().unwrap(), certificate).await;
  let mut echo = client
    .sender
    .send_request(
      http::Request::builder()
        .method(http::Method::POST)
        .uri("https://localhost/echo")
        .body(())
        .unwrap(),
    )
    .await
    .unwrap();
  echo.send_data(Bytes::from_static(b"first")).await.unwrap();
  assert_eq!(
    echo.recv_response().await.unwrap().status(),
    http::StatusCode::OK
  );
  let mut first = echo.recv_data().await.unwrap().unwrap();
  assert_eq!(first.copy_to_bytes(first.remaining()), "first");
  let mut trailers = http::HeaderMap::new();
  trailers.insert("x-checksum", "verified".parse().unwrap());
  echo.send_trailers(trailers).await.unwrap();
  echo.finish().await.unwrap();
  assert!(echo.recv_data().await.unwrap().is_none());
  assert_eq!(
    echo.recv_trailers().await.unwrap().unwrap()["x-checksum"],
    "verified"
  );
  let mut transport = client
    .sender
    .send_request(
      http::Request::builder()
        .uri("https://localhost/transport")
        .body(())
        .unwrap(),
    )
    .await
    .unwrap();
  transport.finish().await.unwrap();
  transport.recv_response().await.unwrap();
  let mut body = transport.recv_data().await.unwrap().unwrap();
  assert_eq!(body.copy_to_bytes(body.remaining()), "Http3");
  let mut pending = client
    .sender
    .send_request(
      http::Request::builder()
        .uri("https://localhost/pending")
        .body(())
        .unwrap(),
    )
    .await
    .unwrap();
  pending.finish().await.unwrap();
  started.notified().await;
  handle.trigger();
  handle.result().await.unwrap();
  assert_eq!(Arc::strong_count(&marker), 1);
  client.close().await;
}
