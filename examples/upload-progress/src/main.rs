use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::middleware::IntoMiddleware;
use tako::middleware::upload_progress::ProgressTracker;
use tako::middleware::upload_progress::UploadProgress;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;
use tako::types::Request;

async fn upload_handler(req: Request) -> impl Responder {
  // Access the progress tracker from request extensions
  let info = req
    .extensions()
    .get::<ProgressTracker>()
    .map(|tracker| {
      let bytes = tracker.bytes_read();
      let total = tracker.total_bytes();
      let pct = tracker.percent().unwrap_or(0);
      format!("Upload complete: {bytes} bytes received (total: {total:?}, {pct}%)")
    })
    .unwrap_or_else(|| "No progress tracker found".to_string());

  info
}

fn main() -> Result<()> {
  tracing_subscriber::fmt::init();

  let progress = UploadProgress::new()
    .on_progress(|state| {
      let pct = state
        .percent()
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "?%".into());
      println!(
        "Upload progress: {} / {} bytes ({pct})",
        state.bytes_read,
        state
          .total_bytes
          .map(|t| t.to_string())
          .unwrap_or_else(|| "unknown".into()),
      );
    })
    .min_notify_interval_bytes(1024); // Notify at most every 1KB

  let mw = progress.into_middleware();

  let mut router = Router::new();
  router
    .route(Method::POST, "/upload", upload_handler)
    .middleware(mw);

  println!("Upload progress server on http://127.0.0.1:8080");
  println!("Test with: curl -X POST -d @somefile http://127.0.0.1:8080/upload");

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
