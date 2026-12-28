//! A gRPC service that writes reports in the background. The tutorial "gRPC with background
//! jobs" goes through it.

mod api;
mod jobs;
mod messages;
mod reports;

use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::grpc::health::HealthRegistry;
use tako::grpc::health::ServingStatus;
use tako::server::DrainSignal;
use tako::server::H2c;
use tako::types::BoxError;

use crate::reports::Reports;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), BoxError> {
  let reports = Reports::default();
  let queue = jobs::queue(reports.clone());
  let workers = queue.spawn();

  let drain = DrainSignal::new();
  let mut router = api::router(reports, queue, drain.clone());
  let health = HealthRegistry::new();
  health.set_status("", ServingStatus::Serving);
  health.register(&mut router);

  let address = std::env::var("LISTEN").unwrap_or_else(|_| "127.0.0.1:50051".into());
  println!("reports on {address}");
  let server = Server::builder()
    .thread_per_core(Backend::Tokio)
    .on_shutdown(move || health.shutdown())
    .drain_signal(drain)
    .listen(H2c, address)
    .start(router)?;

  let served = server.shutdown_on_signal().await;
  // Calls that end during the drain can still push jobs, so the queue stops last.
  workers.shutdown(Duration::from_secs(30)).await?;
  served?;
  Ok(())
}
