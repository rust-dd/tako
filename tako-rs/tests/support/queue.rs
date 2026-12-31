use std::time::Duration;
use std::time::Instant;

pub async fn wait_until(mut condition: impl FnMut() -> bool) {
  let deadline = Instant::now() + Duration::from_secs(2);
  while !condition() {
    assert!(Instant::now() < deadline, "the queue did not settle");
    tako::time::sleep(Duration::from_millis(1)).await;
  }
}
