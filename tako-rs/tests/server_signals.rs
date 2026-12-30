#![cfg(feature = "signals")]

use std::sync::Arc;
use std::time::Duration;

use tako::Backend;
use tako::Server;
use tako::router::Router;
use tako::server::Http1;
use tako::signals::app_signals;
use tako::signals::ids;

#[cfg_attr(feature = "compio", compio::test)]
#[cfg_attr(not(feature = "compio"), tokio::test)]
async fn lifecycle_events_bracket_the_listener_and_release_router_state() {
  let state = Arc::new(());
  let mut router = Router::new();
  router.with_state(state.clone());
  router.get("/", || async { "ok" });
  let mut started = app_signals().subscribe(ids::SERVER_STARTED);
  let mut stopped = app_signals().subscribe(ids::SERVER_STOPPED);
  #[cfg(not(feature = "compio"))]
  let server = Server::builder()
    .multi_threaded(Backend::Tokio)
    .on_current_runtime();
  #[cfg(feature = "compio")]
  let server = Server::builder()
    .thread_per_core(Backend::Compio)
    .workers(1);
  let handle = server.listen(Http1, "127.0.0.1:0").start(router).unwrap();
  let address = handle.local_addr().unwrap();
  let event = started.recv().await.unwrap();
  assert_eq!(event.metadata["addr"], address.to_string());
  assert!(stopped.try_recv().is_err());
  handle.shutdown(Duration::from_secs(10)).await.unwrap();
  let event = stopped.try_recv().unwrap();
  assert_eq!(event.metadata["addr"], address.to_string());
  assert_eq!(event.metadata["transport"], "tcp");
  assert_eq!(Arc::strong_count(&state), 1);
}
