use std::time::Duration;

use tako_rs_core::router::Router;
use tako_rs_server::Http1;
use tako_rs_server::WorkerState;

#[tokio::test]
async fn clean_shutdown_stops_and_joins_every_worker() {
  let handle = crate::per_core()
    .workers(2)
    .listen(Http1, "127.0.0.1:0")
    .start(Router::new())
    .unwrap();
  assert_eq!(handle.workers(), [WorkerState::Running; 2]);

  handle.trigger();
  tokio::time::timeout(Duration::from_secs(2), handle.result())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(handle.workers(), [WorkerState::Stopped; 2]);
  handle.wait().unwrap();
}

#[test]
fn every_bind_failing_reports_an_error_instead_of_waiting_forever() {
  let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  let address = occupied.local_addr().unwrap();

  for balance in [false, true] {
    let error = crate::per_core()
      .workers(2)
      .balance_connections(balance)
      .listen(Http1, address)
      .start(Router::new())
      .unwrap_err();
    assert_eq!(
      error.downcast_ref::<std::io::Error>().unwrap().kind(),
      std::io::ErrorKind::AddrInUse,
      "{error}"
    );
  }
}

#[test]
fn a_negative_backlog_is_refused() {
  let error = crate::per_core()
    .backlog(-1)
    .listen(Http1, "127.0.0.1:0")
    .start(Router::new())
    .unwrap_err();
  assert!(error.to_string().contains("backlog"), "{error}");
}
