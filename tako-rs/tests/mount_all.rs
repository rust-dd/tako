//! Its own test binary, so `TAKO_ROUTES` holds only the routes declared here.

use http::Method;
use http::StatusCode;
use tako::delete;
use tako::extractors::typed_params::TypedParams;
use tako::get;
use tako::post;
use tako::responder::Responder;
use tako::router::Router;
use tako::testing::TestClient;

#[get("/m/users/{id: u64}")]
async fn m_get_user(TypedParams(p): TypedParams<MGetUserParams>) -> impl Responder {
  format!("user={}", p.id)
}

#[post("/m/users")]
async fn m_create_user() -> impl Responder {
  "created"
}

#[delete("/m/users/{id: u64}")]
async fn m_delete_user(TypedParams(p): TypedParams<MDeleteUserParams>) -> impl Responder {
  format!("deleted={}", p.id)
}

#[tako::head("/m/head")]
async fn m_head() -> impl Responder {
  StatusCode::ACCEPTED
}

#[tako::options("/m/options")]
async fn m_options() -> impl Responder {
  StatusCode::NO_CONTENT
}

#[tokio::test]
async fn mount_all_registers_every_attribute_route() {
  let mut router = Router::new();
  router.mount_all();
  let client = TestClient::new(router);
  assert_eq!(
    client.head("/m/head").send().await.status(),
    StatusCode::ACCEPTED
  );
  assert_eq!(
    client
      .request(Method::OPTIONS, "/m/options")
      .send()
      .await
      .status(),
    StatusCode::NO_CONTENT
  );

  let resp = client.get("/m/users/42").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "user=42");

  let resp = client.post("/m/users").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "created");

  let resp = client.delete("/m/users/7").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "deleted=7");
}
