use std::borrow::Borrow;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use scc::HashIndex;

use super::RateLimitDecision;
use super::RateLimitSnapshot;

pub(crate) struct Quota {
  /// Requests in a burst.
  pub(crate) limit: u32,
  /// Requests that become free in a second; positive and finite.
  pub(crate) per_sec: f64,
  /// Whether a reset is the whole burst being free, or just enough for the next request.
  pub(crate) resets_whole: bool,
}

/// More than rounding adds to a count of requests.
const SLACK: f64 = 1e-6;

/// Marks a bucket that was evicted: no count.
const EVICTED: u64 = f64::NAN.to_bits();

/// What a key has used, as the count of [`Buckets::freed`] at which its whole burst is free. One
/// number, so requests with the same key wait for no lock, and one that is refused writes nothing.
pub(crate) struct Bucket(AtomicU64);

impl Bucket {
  /// Takes `cost` requests from the quota; `None` if the bucket was evicted.
  fn take(&self, quota: &Quota, cost: f64, freed: f64) -> Option<RateLimitDecision> {
    let limit = f64::from(quota.limit);
    let mut free_at = self.0.load(Ordering::Relaxed);
    let (used, allowed) = loop {
      if free_at == EVICTED {
        return None;
      }
      let used = (f64::from_bits(free_at) - freed).max(0.0);
      let next = used + cost;
      if next > limit + SLACK {
        break (used, false);
      }
      let (seen, next_free_at) = (free_at, (freed + next).to_bits());
      match self.replace(seen, next_free_at) {
        Ok(_) => break (next, true),
        Err(now) => free_at = now,
      }
    };
    let free = limit - used;
    let seconds = |requests: f64| ((requests - SLACK) / quota.per_sec).ceil() as u64;
    let until_next = seconds(cost - free);
    let snapshot = RateLimitSnapshot {
      limit: quota.limit,
      remaining: (free + SLACK) as u32,
      reset_secs: if quota.resets_whole {
        seconds(used)
      } else {
        until_next
      },
      retry_after_secs: if allowed { 0 } else { until_next.max(1) },
    };
    Some(if allowed { Ok(snapshot) } else { Err(snapshot) })
  }

  /// Marks the bucket if its whole burst is free: a new one says the same.
  fn evict(&self, freed: f64) -> bool {
    let free_at = self.0.load(Ordering::Relaxed);
    f64::from_bits(free_at) <= freed && self.replace(free_at, EVICTED).is_ok()
  }

  fn replace(&self, seen: u64, new: u64) -> Result<u64, u64> {
    (self.0).compare_exchange(seen, new, Ordering::Relaxed, Ordering::Relaxed)
  }
}

/// The quota each key has used.
pub(crate) struct Buckets<K> {
  quota: Quota,
  start: Instant,
  /// Shared, since the index copies its values when it grows.
  pub(crate) by_key: HashIndex<K, Arc<Bucket>>,
}

impl<K: Clone + Eq + Hash + 'static> Buckets<K> {
  pub(crate) fn new(quota: Quota) -> Self {
    Self {
      quota,
      start: Instant::now(),
      by_key: HashIndex::default(),
    }
  }

  /// The requests that have become free since the start, for a key that uses them all.
  fn freed(&self) -> f64 {
    self.start.elapsed().as_secs_f64() * self.quota.per_sec
  }

  /// `new_key` runs for a key that has no bucket.
  pub(crate) fn take<Q: Eq + Hash + ?Sized>(
    &self,
    key: &Q,
    new_key: impl FnOnce() -> K,
    cost: u32,
  ) -> RateLimitDecision
  where
    K: Borrow<Q>,
  {
    let (freed, cost) = (self.freed(), f64::from(cost));
    let take = |bucket: &Bucket| bucket.take(&self.quota, cost, freed);
    let known = self.by_key.peek_with(key, |_, bucket| take(bucket));
    if let Some(decision) = known.flatten() {
      return decision;
    }
    let unused = || Arc::new(Bucket(AtomicU64::new(freed.to_bits())));
    let mut entry = self.by_key.entry_sync(new_key()).or_insert_with(unused);
    loop {
      if let Some(decision) = take(entry.get()) {
        return decision;
      }
      entry.update(unused());
    }
  }

  /// Drops the keys whose whole burst is free.
  pub(crate) async fn evict(&self) {
    let freed = self.freed();
    let keep = |_: &K, bucket: &Arc<Bucket>| !bucket.evict(freed);
    self.by_key.retain_async(keep).await;
  }
}
