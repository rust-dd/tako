use std::sync::Arc;
use std::time::Duration;

use tako_rs_core::rt::spawn_from_drop;

use crate::stores::IdempotencyEntry;
use crate::stores::IdempotencyStore;
use crate::stores::StoreResult;
use crate::stores::runtime;

/// The waits between tries to store a response in a store that fails.
const WAITS: [Duration; 4] = [
  Duration::from_millis(100),
  Duration::from_secs(1),
  Duration::from_secs(5),
  Duration::from_secs(20),
];

/// The key that a request owns while its handler runs. Dropped, it is free for a retry.
pub(crate) struct Lease {
  store: Arc<dyn IdempotencyStore>,
  key: String,
  token: String,
  /// Cleared once a retry must not run the handler again.
  pub(crate) frees_key: bool,
}

impl Lease {
  pub(crate) fn new(store: Arc<dyn IdempotencyStore>, key: String, token: String) -> Self {
    Self {
      store,
      key,
      token,
      frees_key: true,
    }
  }

  pub(crate) async fn complete(&self, entry: IdempotencyEntry, ttl: Duration) -> StoreResult<()> {
    let stored = (self.store).complete(&self.key, &self.token, entry, ttl);
    if !stored.await? {
      tracing::warn!("idempotency lease expired before response completion");
    }
    Ok(())
  }

  /// Goes on trying after a first failure. Until then a retry finds the key in use.
  pub(crate) async fn complete_later(self, entry: IdempotencyEntry, ttl: Duration) {
    for wait in WAITS {
      runtime::sleep(wait).await;
      match self.complete(entry.clone(), ttl).await {
        Ok(()) => return,
        Err(error) => tracing::warn!(%error, "an idempotent response is still not stored"),
      }
    }
    tracing::error!("gave up on storing an idempotent response; its key stays in use for now");
  }

  pub(crate) async fn release(mut self) {
    match self.store.remove(&self.key, &self.token).await {
      Ok(_) => self.frees_key = false,
      Err(error) => tracing::warn!(%error, "idempotency lease cleanup failed"),
    }
  }
}

impl Drop for Lease {
  fn drop(&mut self) {
    if !self.frees_key {
      return;
    }
    let store = self.store.clone();
    let key = std::mem::take(&mut self.key);
    let token = std::mem::take(&mut self.token);
    // Async cleanup is best-effort on cancellation; the backend lease also expires.
    spawn_from_drop(async move {
      if let Err(error) = store.remove(&key, &token).await {
        tracing::warn!(%error, "idempotency lease cleanup failed");
      }
    });
  }
}
