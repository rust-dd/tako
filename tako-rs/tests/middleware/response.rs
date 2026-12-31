use http_body_util::BodyExt;

use super::*;

/// Without a `Content-Length`, which `TestClient` would add.
fn upload(body: &'static str) -> Request {
  http::Request::builder()
    .method(Method::POST)
    .uri("/upload")
    .body(TakoBody::from(body))
    .unwrap()
}

#[tokio::test]
async fn body_limit_within_limit() {
  use tako::middleware::body_limit::BodyLimit;

  let mut router = Router::new();
  router.route(Method::POST, "/upload", |_req: Request| async { "ok" });
  router.wrap(BodyLimit::new(1024));

  let req = upload("small body");
  let resp = router.dispatch(req).await;
  assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn body_limit_content_length_reject() {
  use tako::middleware::body_limit::BodyLimit;

  let mut router = Router::new();
  router.route(Method::POST, "/upload", |_req: Request| async { "ok" });
  router.wrap(BodyLimit::new(10));

  let mut req = upload("this body is too large");
  req
    .headers_mut()
    .insert("content-length", "22".parse().unwrap());

  let resp = router.dispatch(req).await;
  assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn body_limit_runtime_reject() {
  use tako::middleware::body_limit::BodyLimit;

  let mut router = Router::new();
  router.route(Method::POST, "/upload", |req: Request| async move {
    let (_, body) = req.into_parts();
    match body.collect().await {
      Ok(_) => http::Response::builder()
        .status(StatusCode::OK)
        .body(TakoBody::from("ok"))
        .unwrap(),
      Err(_) => http::Response::builder()
        .status(StatusCode::PAYLOAD_TOO_LARGE)
        .body(TakoBody::from("Body exceeds allowed size"))
        .unwrap(),
    }
  });
  router.wrap(BodyLimit::new(5));

  let req = upload("too large");
  let resp = router.dispatch(req).await;
  assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
  assert_eq!(
    resp.into_body().collect().await.unwrap().to_bytes(),
    "Body exceeds allowed size"
  );
}

#[tokio::test]
async fn security_headers_default() {
  use tako::middleware::security_headers::SecurityHeaders;

  let mut router = Router::new();
  router.route(Method::GET, "/", |_req: Request| async { "ok" });
  router.wrap(SecurityHeaders::new());

  let client = TestClient::new(router);
  let resp = client.get("/").send().await;
  assert_eq!(
    resp.headers().get("x-content-type-options").unwrap(),
    "nosniff"
  );
  assert_eq!(resp.headers().get("x-frame-options").unwrap(), "DENY");
  assert!(resp.headers().get("x-xss-protection").is_none());
  assert_eq!(
    resp.headers().get("referrer-policy").unwrap(),
    "strict-origin-when-cross-origin"
  );
  assert!(resp.headers().get("strict-transport-security").is_none());
}

#[tokio::test]
async fn security_headers_with_hsts() {
  use tako::middleware::security_headers::SecurityHeaders;

  let mut router = Router::new();
  router.route(Method::GET, "/", |_req: Request| async { "ok" });
  router.wrap(SecurityHeaders::new().hsts(true).hsts_max_age(300));

  let client = TestClient::new(router);
  let resp = client.get("/").send().await;
  let hsts = resp
    .headers()
    .get("strict-transport-security")
    .unwrap()
    .to_str()
    .unwrap();
  assert!(hsts.contains("max-age=300"));
  assert!(hsts.contains("includeSubDomains"));
}

#[tokio::test]
async fn security_headers_custom_frame_options() {
  use tako::middleware::security_headers::SecurityHeaders;

  let mut router = Router::new();
  router.route(Method::GET, "/", |_req: Request| async { "ok" });
  router.wrap(SecurityHeaders::new().frame_options("SAMEORIGIN"));

  let client = TestClient::new(router);
  let resp = client.get("/").send().await;
  assert_eq!(resp.headers().get("x-frame-options").unwrap(), "SAMEORIGIN");
}

#[tokio::test]
async fn request_id_generated() {
  use tako::middleware::request_id::RequestId;

  let mut router = Router::new();
  router.route(Method::GET, "/", |_req: Request| async { "ok" });
  router.wrap(RequestId::new());

  let client = TestClient::new(router);
  let resp = client.get("/").send().await;
  assert!(resp.headers().get("x-request-id").is_some());
}

#[tokio::test]
async fn request_id_preserved() {
  use tako::middleware::request_id::RequestId;

  let mut router = Router::new();
  router.route(Method::GET, "/", |_req: Request| async { "ok" });
  router.wrap(RequestId::new());

  let client = TestClient::new(router);
  let resp = client
    .get("/")
    .header("x-request-id", "abc123")
    .send()
    .await;
  assert_eq!(resp.headers().get("x-request-id").unwrap(), "abc123");
}

#[tokio::test]
async fn request_id_custom_header() {
  use tako::middleware::request_id::RequestId;

  let mut router = Router::new();
  router.route(Method::GET, "/", |_req: Request| async { "ok" });
  router.wrap(
    RequestId::new()
      .header_name("X-Correlation-ID")
      .generator(|| "corr-123".to_string()),
  );

  let client = TestClient::new(router);
  let resp = client.get("/").send().await;
  assert_eq!(resp.headers().get("x-correlation-id").unwrap(), "corr-123");
}
