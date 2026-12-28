use std::sync::Arc;
use std::time::Duration;

use tako::Backend;
use tako::Method;
use tako::Server;
use tako::StatusCode;
use tako::extractors::params::Params;
use tako::extractors::state::State;
use tako::queue::Job;
use tako::queue::PushOptions;
use tako::queue::Queue;
use tako::queue::RetryPolicy;
use tako::router::Router;
use tako::server::Http1;

mod store;

/// Two requests for one user within a minute send one mail.
async fn welcome(
  State(queue): State<Queue>,
  Params(user): Params<u64>,
) -> Result<(StatusCode, String), StatusCode> {
  let options = PushOptions::default()
    .dedup_key(user.to_string())
    .dedup_for(Duration::from_secs(60));
  match queue.push_with("welcome", &user, options).await {
    Ok(id) => Ok((StatusCode::ACCEPTED, format!("job {id}\n"))),
    Err(error) => {
      tracing::error!(%error, "the job was not stored");
      Err(StatusCode::SERVICE_UNAVAILABLE)
    }
  }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
  tracing_subscriber::fmt::init();

  let url = std::env::var("DATABASE_URL")?;
  let store = store::PostgresJobs::connect(&url).await?;
  let queue = Queue::builder()
    .workers(8)
    .retry(RetryPolicy::exponential(5, Duration::from_secs(1)))
    .backend(Arc::new(store))
    .poll_interval(Duration::from_millis(200))
    .build();

  queue.register("welcome", |job: Job| async move {
    let user = job.deserialize::<u64>()?;
    tracing::info!(user, job = %job.id, "sending the welcome mail");
    Ok(())
  });
  let workers = queue.spawn();

  let mut router = Router::new();
  router.with_state(queue);
  router.route(Method::POST, "/welcome/{user}", welcome);

  let server = Server::builder()
    .multi_threaded(Backend::Tokio)
    .on_current_runtime()
    .listen(Http1, "127.0.0.1:8080")
    .start(router)?;

  tokio::select! {
    result = server.result() => result?,
    signal = tako::shutdown_signal() => {
      signal?;
      server.shutdown(Duration::from_secs(5)).await;
    }
  }
  workers.shutdown(Duration::from_secs(30)).await?;
  Ok(())
}
