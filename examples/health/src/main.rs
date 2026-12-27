use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::ServerConfig;
use tako::ServerError;
use tako::middleware::healthcheck::Healthcheck;
use tako::middleware::healthcheck::Probe;
use tako::router::Router;
use tako::server::Http1;

async fn database_answers() -> Result<(), String> {
  Ok(())
}

fn main() -> Result<(), ServerError> {
  let health = Healthcheck::new().probe(Probe::new("database", database_answers));
  let readiness = health.handle();

  let mut router = Router::new();
  router.get("/", || async { "hello" });
  router.wrap(health);

  let config = ServerConfig {
    shutdown_delay: Duration::from_secs(5),
    drain_timeout: Duration::from_secs(20),
    ..ServerConfig::default()
  };
  Server::builder()
    .thread_per_core(Backend::Tokio)
    .config(config)
    .on_shutdown(move || readiness.drain())
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)
}
