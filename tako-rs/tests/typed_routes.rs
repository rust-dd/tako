use http::Method;
use http::StatusCode;
use tako::delete;
use tako::extractors::typed_params::TypedParams;
use tako::get;
use tako::patch;
use tako::post;
use tako::put;
use tako::responder::Responder;
use tako::route;
use tako::router::Router;
use tako::testing::TestClient;

#[route(GET, "/users/{id: u64}", name = "SinglePath")]
async fn one(TypedParams(p): TypedParams<SinglePath>) -> impl Responder {
  format!("id={}", p.id)
}

#[route(GET, "/users/{id: u64}/posts/{post_id: u64}", name = "MultiPath")]
async fn two(TypedParams(p): TypedParams<MultiPath>) -> impl Responder {
  format!("{} {}", p.id, p.post_id)
}

#[route(
  GET,
  "/items/{id: u64}/{name: String}/{ratio: f64}",
  name = "MixedPath"
)]
async fn mixed(TypedParams(p): TypedParams<MixedPath>) -> impl Responder {
  format!("{} {} {}", p.id, p.name, p.ratio)
}

#[tokio::test]
async fn typed_route_single_param_ok() {
  let mut router = Router::new();
  router.route(SinglePath::METHOD, SinglePath::PATH, one);

  let client = TestClient::new(router);
  let resp = client.get("/users/42").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "id=42");
}

#[tokio::test]
async fn typed_route_multi_param_ok() {
  let mut router = Router::new();
  router.route(MultiPath::METHOD, MultiPath::PATH, two);

  let client = TestClient::new(router);
  let resp = client.get("/users/7/posts/3").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "7 3");
}

#[tokio::test]
async fn typed_route_mixed_types_ok() {
  let mut router = Router::new();
  router.route(MixedPath::METHOD, MixedPath::PATH, mixed);

  let client = TestClient::new(router);
  let resp = client.get("/items/9/widget/0.25").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "9 widget 0.25");
}

#[tokio::test]
async fn typed_route_invalid_type_returns_400() {
  let mut router = Router::new();
  router.route(SinglePath::METHOD, SinglePath::PATH, one);

  let client = TestClient::new(router);
  let resp = client.get("/users/abc").send().await;
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
  let body = resp.text().await;
  assert!(body.contains("invalid path param 'id'"), "body was: {body}");
}

#[tokio::test]
async fn typed_route_unknown_path_falls_through_to_404() {
  let mut router = Router::new();
  router.route(SinglePath::METHOD, SinglePath::PATH, one);

  let client = TestClient::new(router);
  let resp = client.get("/elsewhere").send().await;
  assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[route(GET, "/auto/{id: u64}")]
async fn auto_named(TypedParams(p): TypedParams<AutoNamedParams>) -> impl Responder {
  format!("auto={}", p.id)
}

#[tokio::test]
async fn typed_route_auto_struct_name_from_fn() {
  let mut router = Router::new();
  router.route(AutoNamedParams::METHOD, AutoNamedParams::PATH, auto_named);

  let client = TestClient::new(router);
  let resp = client.get("/auto/5").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "auto=5");
  assert_eq!(AutoNamedParams::PATH, "/auto/{id}");
}

#[tokio::test]
async fn typed_route_router_route_chains_middleware() {
  let mut router = Router::new();
  let route = router.route(SinglePath::METHOD, SinglePath::PATH, one);
  route.middleware(async |req, next| next.run(req).await);

  let client = TestClient::new(router);
  let resp = client.get("/users/1").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
}

#[get("/sc/get/{id: u64}")]
async fn sc_get(TypedParams(p): TypedParams<ScGetParams>) -> impl Responder {
  format!("get={}", p.id)
}

#[post("/sc/post/{id: u64}")]
async fn sc_post(TypedParams(p): TypedParams<ScPostParams>) -> impl Responder {
  format!("post={}", p.id)
}

#[put("/sc/put/{id: u64}")]
async fn sc_put(TypedParams(p): TypedParams<ScPutParams>) -> impl Responder {
  format!("put={}", p.id)
}

#[delete("/sc/delete/{id: u64}")]
async fn sc_delete(TypedParams(p): TypedParams<ScDeleteParams>) -> impl Responder {
  format!("delete={}", p.id)
}

#[patch("/sc/patch/{id: u64}")]
async fn sc_patch(TypedParams(p): TypedParams<ScPatchParams>) -> impl Responder {
  format!("patch={}", p.id)
}

#[tokio::test]
async fn shortcut_macros_dispatch_each_method() {
  let mut router = Router::new();
  router.route(ScGetParams::METHOD, ScGetParams::PATH, sc_get);
  router.route(ScPostParams::METHOD, ScPostParams::PATH, sc_post);
  router.route(ScPutParams::METHOD, ScPutParams::PATH, sc_put);
  router.route(ScDeleteParams::METHOD, ScDeleteParams::PATH, sc_delete);
  router.route(ScPatchParams::METHOD, ScPatchParams::PATH, sc_patch);

  let client = TestClient::new(router);
  for (method, uri, want_body) in [
    (Method::GET, "/sc/get/1", "get=1"),
    (Method::POST, "/sc/post/2", "post=2"),
    (Method::PUT, "/sc/put/3", "put=3"),
    (Method::DELETE, "/sc/delete/4", "delete=4"),
    (Method::PATCH, "/sc/patch/5", "patch=5"),
  ] {
    let resp = client.request(method.clone(), uri).send().await;
    assert_eq!(resp.status(), StatusCode::OK, "method {method} on {uri}");
    assert_eq!(resp.text().await, want_body);
  }
}

#[get("/sc/named", name = "HealthOk")]
async fn sc_named() -> impl Responder {
  "ok"
}

#[tokio::test]
async fn shortcut_macros_accept_name_override() {
  assert_eq!(HealthOk::METHOD, Method::GET);
  assert_eq!(HealthOk::PATH, "/sc/named");

  let mut router = Router::new();
  router.route(HealthOk::METHOD, HealthOk::PATH, sc_named);
  let client = TestClient::new(router);
  let resp = client.get("/sc/named").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "ok");
}
