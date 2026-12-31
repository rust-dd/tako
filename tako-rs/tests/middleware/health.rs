use super::*;

#[tokio::test]
async fn tenant_invalid_ids_rejected() {
  use tako::middleware::tenant::Tenant;
  use tako::middleware::tenant::TenantMiddleware;

  let mut router = Router::new();
  router.route(Method::GET, "/", |req: Request| async move {
    req
      .extensions()
      .get::<Tenant>()
      .map_or_else(|| "no-tenant".into(), |t| t.0.clone())
  });
  router.wrap(TenantMiddleware::from_header(
    http::HeaderName::from_static("x-tenant-id"),
  ));

  let client = TestClient::new(router);
  for malicious in ["..", "../etc/passwd", "a/b", "with space", ""] {
    let mut req = client.get("/");
    if !malicious.is_empty() {
      req = req.header("x-tenant-id", malicious);
    }
    let resp = req.send().await;
    assert_eq!(
      resp.text().await,
      "no-tenant",
      "expected rejection for malicious tenant: {malicious:?}"
    );
  }
}

#[tokio::test]
async fn healthcheck_live_endpoint() {
  use tako::middleware::healthcheck::Healthcheck;

  let mut router = Router::new();
  router.route(Method::GET, "/api/anything", |_req: Request| async {
    "user route"
  });
  router.wrap(Healthcheck::new());

  let client = TestClient::new(router);
  let resp = client.get("/live").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert!(resp.text().await.contains("alive"));
}

#[tokio::test]
async fn healthcheck_drain_blocks_ready() {
  use tako::middleware::healthcheck::Healthcheck;

  let mw = Healthcheck::new();
  let handle = mw.handle();

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(mw);

  let client = TestClient::new(router);
  let resp = client.get("/ready").send().await;
  assert_eq!(resp.status(), StatusCode::OK);

  handle.drain();
  let resp = client.get("/ready").send().await;
  assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
  assert!(resp.headers().get("retry-after").is_some());
}

#[tokio::test]
async fn healthcheck_drain_post_requires_token() {
  use tako::middleware::healthcheck::Healthcheck;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(Healthcheck::new());

  let client = TestClient::new(router);
  let resp = client.post("/__drain").send().await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

  let resp = client.get("/__drain").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn healthcheck_drain_token_required_for_state_change() {
  use tako::middleware::healthcheck::Healthcheck;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(Healthcheck::new().drain_token("s3cret"));

  let client = TestClient::new(router);
  let resp = client.post("/__drain").send().await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

  let resp = client
    .post("/__drain")
    .header("x-drain-token", "wrong")
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

  let resp = client
    .post("/__drain")
    .header("x-drain-token", "s3cret")
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn problem_json_passes_through_json() {
  use tako::middleware::problem_json::ProblemJson;

  let mut router = Router::new();
  router.route(Method::GET, "/x", |_req: Request| async {
    let mut resp = http::Response::builder()
      .status(StatusCode::BAD_REQUEST)
      .body(TakoBody::from(r#"{"foo":"bar"}"#))
      .unwrap();
    resp
      .headers_mut()
      .insert("content-type", "application/json".parse().unwrap());
    resp
  });
  router.wrap(ProblemJson::new());

  let client = TestClient::new(router);
  let resp = client.get("/x").send().await;
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
  assert_eq!(
    resp.headers().get("content-type").unwrap(),
    "application/json"
  );
  assert_eq!(resp.text().await, r#"{"foo":"bar"}"#);
}
