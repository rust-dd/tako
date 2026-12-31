use std::time::Duration;

/// The output of `future`, which must be there within a second.
pub async fn bounded<T>(future: impl Future<Output = T>) -> T {
  tako::time::timeout(Duration::from_secs(1), future)
    .await
    .expect("the operation did not finish within a second")
}
