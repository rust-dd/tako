#![cfg(feature = "plugins")]

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::ServerConfig;
use tako::plugins::TakoPlugin;
use tako::router::Router;
use tako::server::Http1;
use tako::server::Runtime;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;

#[derive(Clone)]
struct StartupPlugin(Arc<AtomicUsize>);

impl TakoPlugin for StartupPlugin {
  fn name(&self) -> &'static str {
    "startup-test"
  }
  fn setup(&self, router: &Router) -> anyhow::Result<()> {
    self.0.fetch_add(1, Ordering::SeqCst);
    router.middleware(async |request, next| {
      let mut response = next.run(request).await;
      response
        .headers_mut()
        .insert("x-plugin", "ready".parse().unwrap());
      response
    });
    Ok(())
  }
}

#[tokio::test]
async fn plugins_start_once_and_idle_connections_drain_on_tokio() {
  check(Backend::Tokio).await;
}

#[cfg(feature = "compio")]
#[tokio::test]
async fn plugins_start_once_and_idle_connections_drain_on_compio() {
  check(Backend::Compio).await;
}

async fn check(backend: impl Runtime) {
  let calls = Arc::new(AtomicUsize::new(0));
  let state = Arc::new(());
  let mut router = Router::new();
  router.with_state(state.clone());
  router.plugin(StartupPlugin(calls.clone()));
  router.plugin(tako::plugins::rate_limiter::RateLimiterBuilder::new().build());
  router.timeout(Duration::from_secs(1));
  router.get("/", || async { "ok" });
  let handle = Server::builder()
    .thread_per_core(backend)
    .workers(2)
    .pin_to_core(false)
    .config(
      ServerConfig::default()
        .drain_timeout(Duration::from_secs(5))
        .max_connections(Some(2))
        .header_read_timeout(Some(Duration::from_millis(100))),
    )
    .listen(Http1, "127.0.0.1:0")
    .start(router)
    .unwrap();
  let address = handle.local_addr().unwrap();
  let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
  stream
    .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
    .await
    .unwrap();
  let mut response = [0; 1024];
  let read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut response))
    .await
    .unwrap()
    .unwrap();
  assert!(String::from_utf8_lossy(&response[..read]).contains("x-plugin: ready"));
  let mut partial = tokio::net::TcpStream::connect(address).await.unwrap();
  partial.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
  let mut rejected = Vec::new();
  tokio::time::timeout(Duration::from_secs(1), partial.read_to_end(&mut rejected))
    .await
    .unwrap()
    .unwrap();
  handle.trigger();
  tokio::time::timeout(
    Duration::from_secs(1),
    tokio::task::spawn_blocking(move || handle.wait()),
  )
  .await
  .unwrap()
  .unwrap()
  .unwrap();
  assert_eq!(calls.load(Ordering::SeqCst), 1);
  assert_eq!(Arc::strong_count(&state), 1);
}
