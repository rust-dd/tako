use anyhow::Result;
use tako::Backend;
use tako::Bytes;
use tako::Method;
use tako::Server;
use tako::extractors::extension::Extension;
use tako::middleware::upload_progress::ProgressTracker;
use tako::middleware::upload_progress::UploadProgress;
use tako::router::Router;
use tako::server::Http1;

/// The bytes are counted while the body is read, which `Bytes` does before the handler runs.
async fn upload_handler(Extension(tracker): Extension<ProgressTracker>, _body: Bytes) -> String {
  let bytes = tracker.bytes_read();
  let total = tracker.total_bytes();
  let pct = tracker.percent().unwrap_or(0);
  format!("Upload complete: {bytes} bytes received (total: {total:?}, {pct}%)\n")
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

  let mut router = Router::new();
  router.body_limit(100 << 20);
  router
    .route(Method::POST, "/upload", upload_handler)
    .wrap(progress);

  println!("Upload progress server on http://127.0.0.1:8080");
  println!("Test with: curl --data-binary @somefile http://127.0.0.1:8080/upload");

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
