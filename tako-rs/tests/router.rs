use std::time::Duration;

use http::Method;
use http::StatusCode;
use tako::body::TakoBody;
use tako::router::Router;
use tako::testing::TestClient;
use tako::types::Request;

#[tokio::test]
async fn route_match_returns_200() {
  let mut router = Router::new();
  router.route(Method::GET, "/hello", |_req: Request| async { "Hello" });

  let client = TestClient::new(router);
  let resp = client.get("/hello").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "Hello");
}

#[tokio::test]
async fn route_miss_returns_404() {
  let mut router = Router::new();
  router.route(Method::GET, "/hello", |_req: Request| async { "Hello" });

  let client = TestClient::new(router);
  let resp = client.get("/notfound").send().await;
  assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn custom_fallback() {
  let mut router = Router::new();
  router.route(Method::GET, "/hello", |_req: Request| async { "Hello" });
  router.fallback(|_req: Request| async { (StatusCode::NOT_FOUND, "Custom 404") });

  let client = TestClient::new(router);
  let resp = client.get("/nope").send().await;
  assert_eq!(resp.status(), StatusCode::NOT_FOUND);
  assert_eq!(resp.text().await, "Custom 404");
}

#[tokio::test]
async fn tsr_redirect() {
  let mut router = Router::new();
  router.route_with_tsr(Method::GET, "/api", |_req: Request| async { "API" });

  let client = TestClient::new(router);
  let resp = client.get("/api").send().await;
  assert_eq!(resp.status(), StatusCode::OK);

  let resp = client.get("/api/").send().await;
  assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
  assert_eq!(resp.headers().get("location").unwrap(), "/api");
}

#[tokio::test]
#[should_panic(expected = "Cannot route with TSR for root path")]
async fn tsr_root_panics() {
  let mut router = Router::new();
  router.route_with_tsr(Method::GET, "/", |_req: Request| async { "root" });
}

#[tokio::test]
async fn router_timeout_returns_504() {
  let mut router = Router::new();
  router.timeout(Duration::from_millis(10));
  router.route(Method::GET, "/slow", |_req: Request| async {
    tako::time::sleep(Duration::from_millis(100)).await;
    "done"
  });

  let client = TestClient::new(router);
  let resp = client.get("/slow").send().await;
  assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
}

#[tokio::test]
async fn router_timeout_fallback() {
  let mut router = Router::new();
  router.timeout(Duration::from_millis(10));
  router.timeout_fallback(|_req: Request| async { (StatusCode::GATEWAY_TIMEOUT, "Too slow!") });
  router.route(Method::GET, "/slow", |_req: Request| async {
    tako::time::sleep(Duration::from_millis(100)).await;
    "done"
  });

  let client = TestClient::new(router);
  let resp = client.get("/slow").send().await;
  assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
  assert_eq!(resp.text().await, "Too slow!");
}

#[tokio::test]
async fn error_handler_transforms_5xx() {
  let mut router = Router::new();
  router.route(Method::GET, "/error", |_req: Request| async {
    (StatusCode::INTERNAL_SERVER_ERROR, "oops")
  });
  router.error_handler(|resp| {
    let status = resp.status();
    let mut new_resp = http::Response::new(TakoBody::from(format!(
      "{{\"error\":\"{}\"}}",
      status.as_u16()
    )));
    *new_resp.status_mut() = status;
    new_resp.headers_mut().insert(
      http::header::CONTENT_TYPE,
      "application/json".parse().unwrap(),
    );
    new_resp
  });

  let client = TestClient::new(router);
  let resp = client.get("/error").send().await;
  assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
  assert_eq!(
    resp.headers().get("content-type").unwrap(),
    "application/json"
  );
  assert_eq!(resp.text().await, "{\"error\":\"500\"}");
}

#[tokio::test]
async fn error_handler_ignores_non_5xx() {
  let mut router = Router::new();
  router.route(Method::GET, "/ok", |_req: Request| async { "ok" });
  router.error_handler(|_resp| {
    let mut r = http::Response::new(TakoBody::from("transformed"));
    *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    r
  });

  let client = TestClient::new(router);
  let resp = client.get("/ok").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "ok");
}

#[tokio::test]
async fn multiple_routes_different_methods() {
  let mut router = Router::new();
  router.route(Method::GET, "/item", |_req: Request| async { "get" });
  router.route(Method::POST, "/item", |_req: Request| async { "post" });

  let client = TestClient::new(router);
  let resp_get = client.get("/item").send().await;
  assert_eq!(resp_get.status(), StatusCode::OK);
  assert_eq!(resp_get.text().await, "get");

  let resp_post = client.post("/item").send().await;
  assert_eq!(resp_post.status(), StatusCode::OK);
  assert_eq!(resp_post.text().await, "post");
}

#[path = "router/composition.rs"]
mod composition;
#[path = "router/middleware.rs"]
mod middleware;
#[cfg(feature = "plugins")]
#[path = "router/plugins.rs"]
mod plugins;
