use std::sync::Arc;

use async_trait::async_trait;

use crate::stores::RateLimitDecision;
use crate::stores::RateLimitStore;
use crate::stores::StoreResult;
use crate::stores::quota::Buckets;
use crate::stores::quota::Quota;

/// Token-bucket in-memory rate limiter.
#[derive(Clone)]
pub struct MemoryRateLimitStore(Arc<Buckets<String>>);

impl MemoryRateLimitStore {
  /// `capacity` is the burst size; `refill_per_sec` adds tokens continuously. Panics unless both
  /// are positive and finite.
  pub fn new(capacity: u32, refill_per_sec: f64) -> Self {
    assert!(
      capacity > 0 && refill_per_sec.is_finite() && refill_per_sec > 0.0,
      "capacity and refill rate must be positive and finite"
    );
    Self(Arc::new(Buckets::new(Quota {
      limit: capacity,
      per_sec: refill_per_sec,
      resets_whole: false,
    })))
  }
}

#[async_trait]
impl RateLimitStore for MemoryRateLimitStore {
  async fn consume(&self, key: &str, cost: u32) -> StoreResult<RateLimitDecision> {
    Ok(self.0.take(key, || key.to_owned(), cost))
  }

  async fn sweep(&self) -> StoreResult<()> {
    self.0.evict().await;
    Ok(())
  }
}
