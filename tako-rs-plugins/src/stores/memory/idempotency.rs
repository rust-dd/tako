use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use parking_lot::Mutex;
use scc::HashMap as SccHashMap;
use scc::hash_map::Entry;
use tako_rs_core::rt::later;

use crate::stores::IdempotencyBegin;
use crate::stores::IdempotencyEntry;
use crate::stores::IdempotencyStore;
use crate::stores::StoreResult;

struct Record {
  entry: IdempotencyEntry,
  lease: String,
  notify: Arc<tokio::sync::Notify>,
  expires: Instant,
}

/// A response that is kept for retries.
struct Kept {
  key: String,
  lease: String,
  bytes: usize,
  expires: Instant,
}

impl Kept {
  /// What a record takes besides its key, headers and body: its places in the map and the queue,
  /// two lease tokens and the `Notify`.
  const OVERHEAD: usize = size_of::<(String, Record)>() + size_of::<Self>() + 128;

  fn new(key: &str, lease: &str, entry: &IdempotencyEntry, expires: Instant) -> Self {
    let headers = (entry.headers.iter())
      .map(|header| size_of_val(header) + header.0.len() + header.1.len())
      .sum::<usize>();
    Self {
      bytes: Self::OVERHEAD + 2 * key.len() + headers + entry.body.len(),
      key: key.to_owned(),
      lease: lease.to_owned(),
      expires,
    }
  }
}

#[derive(Default)]
struct Responses {
  oldest_first: VecDeque<Kept>,
  bytes: usize,
  /// Whether the log says since the last sweep that the store is too small.
  warned: bool,
}

impl Responses {
  /// Takes `new` in and returns the oldest ones, which no longer fit beside it.
  fn add(&mut self, new: Kept, max_bytes: usize) -> Vec<Kept> {
    let mut dropped = Vec::new();
    self.bytes += new.bytes;
    while self.bytes > max_bytes
      && let Some(old) = self.oldest_first.pop_front()
    {
      self.bytes -= old.bytes;
      dropped.push(old);
    }
    self.oldest_first.push_back(new);
    dropped
  }

  fn expire(&mut self, now: Instant) {
    self.oldest_first.retain(|kept| kept.expires > now);
    self.bytes = self.oldest_first.iter().map(|kept| kept.bytes).sum();
    self.warned = false;
  }
}

#[derive(Default)]
struct Inner {
  records: SccHashMap<String, Record>,
  responses: Mutex<Responses>,
}

/// In-memory idempotency leases; pending ownership expires after 300 seconds by default.
#[derive(Clone)]
pub struct MemoryIdempotencyStore {
  inner: Arc<Inner>,
  inflight_ttl: Duration,
  max_bytes: usize,
}
impl Default for MemoryIdempotencyStore {
  fn default() -> Self {
    Self {
      inner: Arc::default(),
      inflight_ttl: Duration::from_secs(300),
      max_bytes: 64 * 1024 * 1024,
    }
  }
}
impl MemoryIdempotencyStore {
  pub fn new() -> Self {
    Self::default()
  }
  /// Set the pending lease lifetime above the maximum handler duration.
  pub fn with_inflight_ttl(mut self, ttl: Duration) -> Self {
    self.inflight_ttl = ttl;
    self
  }
  /// How much memory the responses may take, 64 MiB by default. The oldest go first, and a retry
  /// of theirs runs the handler again; the newest one always stays.
  pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
    self.max_bytes = max_bytes;
    self
  }
  async fn keep(&self, response: Kept) {
    let (dropped, warns) = {
      let mut responses = self.inner.responses.lock();
      let dropped = responses.add(response, self.max_bytes);
      let early = dropped.iter().any(|old| old.expires > Instant::now());
      let warns = early && !std::mem::replace(&mut responses.warned, true);
      (dropped, warns)
    };
    if warns {
      tracing::warn!(
        max_bytes = self.max_bytes,
        "the idempotency store is full: a retry of its oldest requests runs their handler again"
      );
    }
    for old in dropped {
      let records = &self.inner.records;
      records
        .remove_if_async(&old.key, |record| record.lease == old.lease)
        .await;
    }
  }
}
#[async_trait]
impl IdempotencyStore for MemoryIdempotencyStore {
  async fn get(&self, key: &str) -> StoreResult<Option<IdempotencyEntry>> {
    let Some(record) = self.inner.records.get_async(key).await else {
      return Ok(None);
    };
    Ok((record.expires > Instant::now()).then(|| record.entry.clone()))
  }
  async fn begin(&self, key: &str, payload_sig: [u8; 32]) -> StoreResult<IdempotencyBegin> {
    let lease = uuid::Uuid::new_v4().simple().to_string();
    let record = Record {
      lease: lease.clone(),
      notify: Arc::new(tokio::sync::Notify::new()),
      expires: later(Instant::now(), self.inflight_ttl),
      entry: IdempotencyEntry::pending(payload_sig),
    };
    match self.inner.records.entry_async(key.to_owned()).await {
      Entry::Vacant(slot) => {
        slot.insert_entry(record);
      }
      Entry::Occupied(mut slot) => {
        if slot.get().expires > Instant::now() {
          return Ok(IdempotencyBegin::Existing(slot.get().entry.clone()));
        }
        *slot.get_mut() = record;
      }
    }
    Ok(IdempotencyBegin::Acquired(lease))
  }
  async fn complete(
    &self,
    key: &str,
    lease: &str,
    entry: IdempotencyEntry,
    ttl: Duration,
  ) -> StoreResult<bool> {
    let Some(mut record) = self.inner.records.get_async(key).await else {
      return Ok(false);
    };
    if record.lease != lease || record.expires <= Instant::now() || record.entry.completed {
      return Ok(false);
    }
    let notify = record.notify.clone();
    let expires = later(Instant::now(), ttl);
    let response = Kept::new(key, lease, &entry, expires);
    record.get_mut().entry = entry;
    record.get_mut().entry.completed = true;
    record.get_mut().expires = expires;
    drop(record);
    notify.notify_waiters();
    self.keep(response).await;
    Ok(true)
  }
  async fn remove(&self, key: &str, lease: &str) -> StoreResult<bool> {
    if let Some((_, record)) = self
      .inner
      .records
      .remove_if_async(key, |record| record.lease == lease)
      .await
    {
      record.notify.notify_waiters();
      Ok(true)
    } else {
      Ok(false)
    }
  }

  async fn wait(
    &self,
    key: &str,
    timeout: Option<Duration>,
  ) -> StoreResult<Option<IdempotencyEntry>> {
    let Some(record) = self.inner.records.get_async(key).await else {
      return Ok(None);
    };
    let notify = record.notify.clone();
    let remaining = record.expires.saturating_duration_since(Instant::now());
    drop(record);
    let mut notified = std::pin::pin!(notify.notified());
    notified.as_mut().enable();
    let entry = self.get(key).await?;
    if entry.as_ref().is_none_or(|entry| entry.completed) {
      return Ok(entry);
    }
    let delay = timeout.map_or(remaining, |timeout| timeout.min(remaining));
    let sleep = std::pin::pin!(crate::stores::runtime::sleep(delay));
    let _ = futures_util::future::select(notified, sleep).await;
    self.get(key).await
  }

  async fn sweep(&self) -> StoreResult<()> {
    let now = Instant::now();
    let records = &self.inner.records;
    records.retain_async(|_, record| record.expires > now).await;
    self.inner.responses.lock().expire(now);
    Ok(())
  }
}
