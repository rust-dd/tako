use super::*;

#[tokio::test]
async fn api_key_valid() {
  use tako::middleware::api_key_auth::ApiKeyAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(ApiKeyAuth::new("secret-key"));

  let client = TestClient::new(router);
  let resp = client
    .get("/api")
    .header("x-api-key", "secret-key")
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "ok");
}

#[tokio::test]
async fn api_key_missing() {
  use tako::middleware::api_key_auth::ApiKeyAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(ApiKeyAuth::new("secret-key"));

  let client = TestClient::new(router);
  let resp = client.get("/api").send().await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
  assert_eq!(resp.headers().get("www-authenticate").unwrap(), "ApiKey");
  assert_eq!(resp.text().await, "API key is missing");
}

#[tokio::test]
async fn api_key_invalid() {
  use tako::middleware::api_key_auth::ApiKeyAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(ApiKeyAuth::new("secret-key"));

  let client = TestClient::new(router);
  let resp = client
    .get("/api")
    .header("x-api-key", "wrong-key")
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
  assert_eq!(resp.text().await, "Invalid API key");
}

#[tokio::test]
async fn api_key_from_query() {
  use tako::middleware::api_key_auth::ApiKeyAuth;
  use tako::middleware::api_key_auth::ApiKeyLocation;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(ApiKeyAuth::new("qkey").location(ApiKeyLocation::Query("api_key")));

  let client = TestClient::new(router);
  let resp = client.get("/api?api_key=qkey").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn api_key_with_verify() {
  use tako::middleware::api_key_auth::ApiKeyAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(ApiKeyAuth::with_verify(|key| key.starts_with("valid_")));

  let client = TestClient::new(router);
  let resp = client
    .get("/api")
    .header("x-api-key", "valid_abc")
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::OK);

  let resp2 = client
    .get("/api")
    .header("x-api-key", "invalid")
    .send()
    .await;
  assert_eq!(resp2.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn basic_auth_missing() {
  use tako::middleware::basic_auth::BasicAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/secure", |_req: Request| async { "ok" });
  router.wrap(BasicAuth::single("admin", "password"));

  let client = TestClient::new(router);
  let resp = client.get("/secure").send().await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
  assert!(
    resp
      .headers()
      .get("www-authenticate")
      .unwrap()
      .to_str()
      .unwrap()
      .contains("Basic realm=")
  );
  assert_eq!(resp.text().await, "Missing credentials");
}

#[tokio::test]
async fn basic_auth_wrong_password() {
  use tako::middleware::basic_auth::BasicAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/secure", |_req: Request| async { "ok" });
  router.wrap(BasicAuth::single("admin", "password"));

  let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "admin:wrong");
  let client = TestClient::new(router);
  let resp = client
    .get("/secure")
    .header("authorization", format!("Basic {encoded}"))
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn basic_auth_custom_realm() {
  use tako::middleware::basic_auth::BasicAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/admin", |_req: Request| async { "ok" });
  router.wrap(BasicAuth::single("admin", "pass").realm("Admin Area"));

  let client = TestClient::new(router);
  let resp = client.get("/admin").send().await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
  let www_auth = resp
    .headers()
    .get("www-authenticate")
    .unwrap()
    .to_str()
    .unwrap()
    .to_string();
  assert!(www_auth.contains("Admin Area"));
}

#[tokio::test]
async fn bearer_auth_missing() {
  use tako::middleware::bearer_auth::BearerAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(BearerAuth::static_token("my-token"));

  let client = TestClient::new(router);
  let resp = client.get("/api").send().await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
  assert_eq!(resp.text().await, "Token is missing");
}

#[tokio::test]
async fn bearer_auth_wrong_token() {
  use tako::middleware::bearer_auth::BearerAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(BearerAuth::static_token("my-token"));

  let client = TestClient::new(router);
  let resp = client
    .get("/api")
    .header("authorization", "Bearer wrong")
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn bearer_auth_wrong_scheme() {
  use tako::middleware::bearer_auth::BearerAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(BearerAuth::static_token("my-token"));

  let client = TestClient::new(router);
  let resp = client
    .get("/api")
    .header("authorization", "Basic dXNlcjpwYXNz")
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn bearer_auth_scheme_is_case_insensitive() {
  use tako::middleware::bearer_auth::BearerAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(BearerAuth::static_token("my-token"));

  let client = TestClient::new(router);
  for variant in &[
    "Bearer my-token",
    "bearer my-token",
    "BEARER my-token",
    "BeArEr my-token",
  ] {
    let resp = client
      .get("/api")
      .header("authorization", *variant)
      .send()
      .await;
    assert_eq!(
      resp.status(),
      StatusCode::OK,
      "scheme {variant:?} must be accepted (RFC 7235 case-insensitive)"
    );
  }
}

#[tokio::test]
async fn basic_auth_scheme_is_case_insensitive() {
  use tako::middleware::basic_auth::BasicAuth;

  let mut router = Router::new();
  router.route(Method::GET, "/api", |_req: Request| async { "ok" });
  router.wrap(BasicAuth::single("user", "pass"));

  let client = TestClient::new(router);
  for variant in &[
    "Basic dXNlcjpwYXNz",
    "basic dXNlcjpwYXNz",
    "BASIC dXNlcjpwYXNz",
  ] {
    let resp = client
      .get("/api")
      .header("authorization", *variant)
      .send()
      .await;
    assert_eq!(
      resp.status(),
      StatusCode::OK,
      "scheme {variant:?} must be accepted (RFC 7235 case-insensitive)"
    );
  }
}
