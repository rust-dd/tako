use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::middleware::basic_auth;
use tako::middleware::bearer_auth;
use tako::responder::Responder;
use tako::server::Http1;
use tako::types::Request;

async fn basic_auth_route(_: Request) -> impl Responder {
  "Basic Auth Route"
}

async fn bearer_auth_route(_: Request) -> impl Responder {
  "Bearer Auth Route"
}

async fn basic_auth_with_verify(_: Request) -> impl Responder {
  "Basic Auth Route with Verify"
}

async fn bearer_auth_with_verify(_: Request) -> impl Responder {
  "Bearer Auth Route with Verify"
}

fn main() -> Result<()> {
  let mut router = tako::router::Router::new();

  let basic = basic_auth::BasicAuth::single("admin", "pw").realm("Admin Area");
  let bearer = bearer_auth::BearerAuth::static_token("my-secret-token");

  router
    .route_with_tsr(Method::GET, "/basic", basic_auth_route)
    .wrap(basic);
  router
    .route_with_tsr(Method::POST, "/bearer", bearer_auth_route)
    .wrap(bearer);

  let basic_with_verify =
    basic_auth::BasicAuth::with_verify(|user, password| user == "admin" && password == "pw")
      .realm("Admin Area");
  let bearer_with_verify = bearer_auth::BearerAuth::with_verify(|token| token == "my-secret-token");

  router
    .route_with_tsr(Method::GET, "/basic_with_verify", basic_auth_with_verify)
    .wrap(basic_with_verify);
  router
    .route_with_tsr(Method::POST, "/bearer_with_verify", bearer_auth_with_verify)
    .wrap(bearer_with_verify);

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
