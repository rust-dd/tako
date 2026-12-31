use super::*;

#[tokio::test]
async fn csrf_safe_method_sets_cookie() {
  use tako::middleware::csrf::Csrf;

  let mut router = Router::new();
  router.route(Method::GET, "/", |_req: Request| async { "ok" });
  router.wrap(Csrf::new());

  let client = TestClient::new(router);
  let resp = client.get("/").send().await;
  assert_eq!(resp.status(), StatusCode::OK);

  let set_cookie = resp
    .headers()
    .get_all("set-cookie")
    .iter()
    .find(|v| v.to_str().unwrap().starts_with("csrf_token="))
    .expect("csrf cookie should be set");
  let cookie_str = set_cookie.to_str().unwrap();
  assert!(cookie_str.contains("SameSite=Strict"));
}

#[tokio::test]
async fn csrf_post_without_token_rejected() {
  use tako::middleware::csrf::Csrf;

  let mut router = Router::new();
  router.route(Method::POST, "/submit", |_req: Request| async { "ok" });
  router.wrap(Csrf::new().bind_to_session(false));

  let client = TestClient::new(router);
  let resp = client.post("/submit").send().await;
  assert_eq!(resp.status(), StatusCode::FORBIDDEN);
  assert_eq!(resp.text().await, "CSRF token mismatch");
}

#[tokio::test]
async fn csrf_post_with_matching_token() {
  use tako::middleware::csrf::Csrf;

  let mut router = Router::new();
  router.route(Method::POST, "/submit", |_req: Request| async { "ok" });
  router.wrap(Csrf::new().bind_to_session(false));

  let token = "test-csrf-token-12345";
  let client = TestClient::new(router);
  let resp = client
    .post("/submit")
    .header("cookie", format!("csrf_token={token}"))
    .header("x-csrf-token", token)
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn csrf_post_mismatched_tokens() {
  use tako::middleware::csrf::Csrf;

  let mut router = Router::new();
  router.route(Method::POST, "/submit", |_req: Request| async { "ok" });
  router.wrap(Csrf::new().bind_to_session(false));

  let client = TestClient::new(router);
  let resp = client
    .post("/submit")
    .header("cookie", "csrf_token=token_a")
    .header("x-csrf-token", "token_b")
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn csrf_bind_to_session_without_session_rejects_post() {
  use tako::middleware::csrf::Csrf;

  let mut router = Router::new();
  router.route(Method::POST, "/submit", |_req: Request| async { "ok" });
  router.wrap(Csrf::new());

  let token = "test-csrf-token-12345";
  let client = TestClient::new(router);
  let resp = client
    .post("/submit")
    .header("cookie", format!("csrf_token={token}"))
    .header("x-csrf-token", token)
    .send()
    .await;
  assert_eq!(resp.status(), StatusCode::FORBIDDEN);
  assert_eq!(
    resp.text().await,
    "CSRF: session required for token binding"
  );
}

#[tokio::test]
async fn csrf_exempt_path() {
  use tako::middleware::csrf::Csrf;

  let mut router = Router::new();
  router.route(Method::POST, "/api/webhook", |_req: Request| async { "ok" });
  router.wrap(Csrf::new().exempt("/api/webhook"));

  let client = TestClient::new(router);
  let resp = client.post("/api/webhook").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
}
