#![cfg(feature = "http2")]

use std::sync::Arc;
use std::time::Duration;

use http::StatusCode;
use http::Version;
use http_body_util::BodyExt;
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioIo;
use tako_rs_core::body::TakoBody;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::router::Router;
use tako_rs_core::types::Request;
use tako_rs_server::H2c;
use tako_rs_server::ServerConfig;
use tokio::net::TcpStream;

#[tokio::test]
async fn h2c_keep_alive_has_a_timer_and_serves_requests() {
  tokio::time::timeout(Duration::from_secs(3), async {
    let state = Arc::new(());
    let mut router = Router::new();
    router.with_state(state.clone());
    router.get("/ping", || async { "ok" });
    router.get("/transport", |req: Request| async move {
      let info = req.extensions().get::<ConnInfo>().unwrap();
      format!("{:?} tls={}", info.transport, info.tls.is_some())
    });
    let config = ServerConfig::default()
      .h2_keep_alive_interval(Some(Duration::from_millis(100)))
      .drain_timeout(Duration::from_millis(100));
    let server = crate::builder()
      .config(config)
      .listen(H2c, "127.0.0.1:0")
      .start(router)
      .unwrap();
    let stream = TcpStream::connect(server.local_addr().unwrap())
      .await
      .unwrap();
    let (mut client, connection) =
      hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .unwrap();
    let connection = tokio::spawn(connection);
    for (path, body) in [
      ("/ping", "ok"),
      ("/transport", "Http2 tls=false"),
      ("/ping", "ok"),
    ] {
      let request = http::Request::builder()
        .uri(format!("http://localhost{path}"))
        .body(TakoBody::empty())
        .unwrap();
      let response = client.send_request(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(response.version(), Version::HTTP_2);
      assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        body
      );
      tokio::time::sleep(Duration::from_millis(250)).await;
    }
    drop(client);
    connection.await.unwrap().unwrap();
    server.shutdown(Duration::from_secs(10)).await.unwrap();
    assert_eq!(Arc::strong_count(&state), 1);
  })
  .await
  .expect("HTTP/2 keep-alive test timed out");
}
