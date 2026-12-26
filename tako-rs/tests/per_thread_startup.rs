#![cfg(all(feature = "plugins", not(feature = "compio")))]

use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::ServerError;
use tako::ServerHandle;
use tako::plugins::TakoPlugin;
use tako::router::Router;
use tako::server::Http1;

// Cleanup stays gated; the timeout only bounds hangs and allows for slow panic diagnostics.
const FAILURE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct BlockingCleanup(Arc<(Mutex<bool>, Condvar)>);

impl BlockingCleanup {
  fn wait(&self) {
    let (released, wake) = self.0.as_ref();
    let _guard = wake
      .wait_while(released.lock().unwrap(), |released| !*released)
      .unwrap();
  }

  fn release(&self) {
    let (released, wake) = self.0.as_ref();
    *released.lock().unwrap() = true;
    wake.notify_all();
  }
}

#[derive(Clone)]
struct FailingPlugin {
  cleanup: BlockingCleanup,
  panic: bool,
}

impl TakoPlugin for FailingPlugin {
  fn name(&self) -> &'static str {
    "blocking-startup-failure"
  }

  fn setup(&self, _: &Router) -> anyhow::Result<()> {
    let cleanup = self.cleanup.clone();
    let (started, ready) = std::sync::mpsc::channel();
    let blocking = move || {
      started.send(()).unwrap();
      cleanup.wait();
    };
    tokio::task::spawn_blocking(blocking);
    ready.recv().unwrap();
    assert!(!self.panic, "plugin startup panic");
    Err(std::io::Error::other("plugin startup failed").into())
  }
}

/// Starts a server whose plugin fails or panics while a blocking task holds cleanup open.
async fn start_with_failing_plugin(
  panic: bool,
) -> Result<Result<ServerHandle, ServerError>, tokio::task::JoinError> {
  let cleanup = BlockingCleanup::default();
  let mut router = Router::new();
  router.plugin(FailingPlugin {
    cleanup: cleanup.clone(),
    panic,
  });
  let start = move || {
    Server::builder()
      .thread_per_core(Backend::Tokio)
      .workers(1)
      .listen(Http1, "127.0.0.1:0")
      .start(router)
  };
  let started = tokio::time::timeout(FAILURE_TIMEOUT, tokio::task::spawn_blocking(start)).await;
  cleanup.release();
  started.expect("startup failure waited for runtime cleanup")
}

#[tokio::test]
async fn startup_error_is_reported_before_runtime_waits_for_blocking_tasks() {
  let error = start_with_failing_plugin(false)
    .await
    .expect("plugin error must not panic")
    .expect_err("start succeeded despite the plugin failing");
  assert!(
    error.to_string().contains("plugin startup failed"),
    "{error}"
  );
}

// Plugin setup runs on the thread that calls `start`, so its panic unwinds from there.
#[tokio::test]
async fn startup_panic_is_reported_before_runtime_waits_for_blocking_tasks() {
  let error = start_with_failing_plugin(true)
    .await
    .expect_err("plugin panic did not reach the caller of start");
  let payload = error.into_panic();
  let message = payload.downcast_ref::<String>().map(String::as_str);
  let message = message.or_else(|| payload.downcast_ref::<&str>().copied());
  assert_eq!(message, Some("plugin startup panic"));
}
