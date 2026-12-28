use anyhow::Result;
use serde::Serialize;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::extractors::json::Json;
use tako::router::Router;
use tako::server::Http1;

#[derive(Serialize)]
pub struct HealthCheck {
  status: String,
}

async fn health() -> Json<HealthCheck> {
  Json(HealthCheck {
    status: "OK".to_string(),
  })
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.route(Method::GET, "/health", health);

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
