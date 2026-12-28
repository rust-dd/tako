use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Response;

use super::StoreResult;

pub(crate) fn unavailable(error: tako_rs_core::types::BoxError) -> Response {
  tracing::error!(%error, "middleware backend failed");
  http::StatusCode::SERVICE_UNAVAILABLE.into_response()
}

pub(crate) use tako_rs_core::rt::sleep;
pub(crate) use tako_rs_core::rt::spawn;

pub(crate) fn sweep<T, F>(store: &Arc<T>, interval: Duration, cleanup: F)
where
  T: ?Sized + Send + Sync + 'static,
  F: Fn(Arc<T>) -> BoxFuture<'static, StoreResult<()>> + Send + 'static,
{
  let weak = Arc::downgrade(store);
  spawn(async move {
    loop {
      sleep(interval).await;
      let Some(store) = weak.upgrade() else {
        break;
      };
      if let Err(error) = cleanup(store).await {
        tracing::warn!(%error, "middleware backend cleanup failed");
      }
    }
  });
}
