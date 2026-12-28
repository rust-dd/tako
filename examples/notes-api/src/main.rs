//! A JSON API with accounts, where everyone has notes of their own. The tutorial "Building a
//! REST API" goes through it.

mod account;
mod app;
mod note;

use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::ServerConfig;
use tako::ServerError;
use tako::middleware::healthcheck::Healthcheck;
use tako::server::Http1;

fn main() -> Result<(), ServerError> {
  let health = Healthcheck::new();
  let readiness = health.handle();
  let router = app::router();
  router.wrap(health);

  let address = std::env::var("LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
  println!("notes on http://{address}");
  Server::builder()
    .thread_per_core(Backend::Tokio)
    .config(ServerConfig {
      drain_timeout: Duration::from_secs(20),
      ..ServerConfig::default()
    })
    .on_shutdown(move || readiness.drain())
    .listen(Http1, address)
    .serve(router)
}
