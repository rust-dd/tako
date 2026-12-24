use std::future::Future;
use std::io;
use std::time::Duration;

pub(super) async fn timeout<F: Future>(duration: Duration, future: F) -> Result<F::Output, ()> {
  tako_rs_core::rt::timeout(duration, future)
    .await
    .map_err(|_| ())
}

/// The operation owns its resources until it finishes, even if its caller is cancelled.
pub(super) async fn blocking<T: Send + 'static>(
  operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
  tako_rs_core::rt::spawn_blocking(operation)
    .await
    .ok_or_else(|| io::Error::other("multipart filesystem task failed"))?
}
