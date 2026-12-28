use std::collections::BTreeSet;
use std::collections::HashMap;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::Notify;

use super::DeadJob;
use super::QueueLimits;
use super::backend::BackendError;
use super::backend::JobId;
use super::backend::Lease;
use super::backend::PushOptions;
use super::backend::Pushed;
use super::backend::QueueBackend;
use super::backend::ReservedJob;
use super::capacity::Budget;
use super::pending::PendingJob;
use super::pending::PendingQueue;
use super::pending::after;
use super::retention::Retention;
use crate::types::BuildHasher;

/// A [`QueueBackend`] in memory, for tests of it and as an example of one. A
/// [`Queue`](super::Queue) without a backend keeps jobs in memory with less work.
#[derive(Default)]
pub struct MemoryBackend {
  inner: Mutex<Inner>,
  limits: QueueLimits,
  budget: Arc<Budget>,
  changed: Notify,
}

/// Empty queues kept for their next job. Names can be unbounded, so not all of them are.
const IDLE_QUEUES: usize = 64;

#[derive(Default)]
struct Inner {
  /// By name; at most [`IDLE_QUEUES`] of them stay once they are empty.
  queues: HashMap<String, PendingQueue, BuildHasher>,
  reserved: HashMap<JobId, Reserved, BuildHasher>,
  /// When each reservation runs out.
  expiry: BTreeSet<(Instant, JobId)>,
  dead_letters: Retention<Arc<DeadJob>>,
  last_id: u128,
  last_generation: u64,
  /// Where the next search starts, so that no queue starves another.
  turn: usize,
}

struct Reserved {
  job: PendingJob,
  generation: u64,
  until: Instant,
}

impl Inner {
  /// Adds a job, which waits for `run_after` or is ready now.
  fn put(&mut self, mut job: PendingJob, run_after: Option<Instant>) {
    job.run_after = run_after.or_else(|| Some(Instant::now()));
    let queue = match self.queues.get_mut(&job.name) {
      Some(queue) => queue,
      None => self.queues.entry(job.name.clone()).or_default(),
    };
    match run_after {
      Some(_) => queue.push(job),
      None => queue.push_ready(job),
    }
  }

  /// Puts the jobs back whose lease ran out.
  fn reclaim(&mut self, now: Instant) {
    while let Some(&(until, id)) = self.expiry.first()
      && until <= now
    {
      self.expiry.pop_first();
      if let Some(Reserved { mut job, .. }) = self.reserved.remove(&id) {
        job.lost = job.lost.saturating_add(1);
        self.put(job, None);
      }
    }
  }

  fn take(&mut self, queues: &[String], now: Instant) -> Option<PendingJob> {
    self.turn = self.turn.wrapping_add(1);
    let start = self.turn % queues.len().max(1);
    let (last, first) = queues.split_at(start);
    let many = self.queues.len() > IDLE_QUEUES;
    for name in first.iter().chain(last) {
      let Some(queue) = self.queues.get_mut(name) else {
        continue;
      };
      let job = queue.pop_ready(now);
      if many && queue.is_idle(now) {
        self.queues.remove(name);
      }
      if job.is_some() {
        return job;
      }
    }
    None
  }

  fn settle(&mut self, held: &Lease) -> Result<PendingJob, BackendError> {
    self.reclaim(Instant::now());
    match self.reserved.get(&held.id) {
      Some(reserved) if reserved.generation == held.generation => {
        self.expiry.remove(&(reserved.until, held.id));
        Ok(self.reserved.remove(&held.id).unwrap().job)
      }
      _ => Err(BackendError::LeaseLost),
    }
  }

  /// When a job of `queues` can run or a lease runs out, whichever is first.
  fn next(&self, queues: &[String]) -> Option<Instant> {
    let jobs = queues.iter().filter_map(|name| self.queues.get(name));
    let jobs = jobs.filter_map(PendingQueue::next_run);
    jobs
      .chain(self.expiry.first().map(|(until, _)| *until))
      .min()
  }
}

impl MemoryBackend {
  pub fn new() -> Self {
    Self::default()
  }

  /// Limits apply across all queue names.
  #[must_use]
  pub fn with_limits(mut self, limits: QueueLimits) -> Self {
    self.limits = limits;
    self.inner.get_mut().dead_letters.set_limits(limits);
    self
  }

  /// Snapshot of the dead letters that shares each entry.
  pub fn dead_letters(&self) -> Vec<Arc<DeadJob>> {
    self.inner.lock().dead_letters.iter().cloned().collect()
  }

  /// Jobs of every queue that wait to run, delayed ones included.
  pub fn pending_count(&self) -> usize {
    self
      .inner
      .lock()
      .queues
      .values()
      .map(PendingQueue::len)
      .sum()
  }

  pub fn reserved_count(&self) -> usize {
    self.inner.lock().reserved.len()
  }

  /// Pending and reserved jobs together, including retries.
  pub fn outstanding_count(&self) -> usize {
    self.budget.usage().0
  }

  pub fn outstanding_payload_bytes(&self) -> usize {
    self.budget.usage().1
  }

  pub fn dead_letter_payload_bytes(&self) -> usize {
    self.inner.lock().dead_letters.bytes()
  }

  /// Dead letters discarded by retention limits since the backend was built.
  pub fn dead_letter_evictions(&self) -> u64 {
    self.inner.lock().dead_letters.evictions()
  }

  fn put_back(
    &self,
    held: &Lease,
    change: impl FnOnce(&mut PendingJob) -> Option<Instant>,
  ) -> Result<(), BackendError> {
    {
      let mut inner = self.inner.lock();
      let mut job = inner.settle(held)?;
      let run_after = change(&mut job);
      inner.put(job, run_after);
    }
    self.changed.notify_waiters();
    Ok(())
  }
}

#[async_trait]
impl QueueBackend for MemoryBackend {
  async fn push(
    &self,
    queue: &str,
    payload: Bytes,
    options: PushOptions,
  ) -> Result<Pushed, BackendError> {
    let id = {
      let mut inner = self.inner.lock();
      let dedup_key = options.dedup_key.map(Arc::<str>::from);
      if let Some(key) = &dedup_key
        && let Some(id) = inner
          .queues
          .get(queue)
          .and_then(|jobs| jobs.existing_id(key))
      {
        return Ok(Pushed::Duplicate(id));
      }
      let permit =
        (self.budget).reserve(payload.len() + options.headers.bytes(), &self.limits, false)?;
      inner.last_id += 1;
      let id = JobId::new(inner.last_id);
      let job = PendingJob {
        _permit: Some(permit),
        id,
        name: queue.to_owned(),
        payload,
        headers: options.headers,
        attempt: 0,
        lost: 0,
        run_after: None,
        dedup_key: dedup_key.clone(),
      };
      inner.put(job, options.delay.map(after));
      if let (Some(key), Some(time)) = (dedup_key, options.dedup_for) {
        inner
          .queues
          .entry(queue.to_owned())
          .or_default()
          .hold(key, id, time);
      }
      id
    };
    self.changed.notify_waiters();
    Ok(Pushed::New(id))
  }

  async fn reserve(
    &self,
    queues: &[String],
    lease: Duration,
  ) -> Result<Option<ReservedJob>, BackendError> {
    let now = Instant::now();
    let mut inner = self.inner.lock();
    inner.reclaim(now);
    let Some(job) = inner.take(queues, now) else {
      return Ok(None);
    };
    inner.last_generation += 1;
    let generation = inner.last_generation;
    let until = after(lease);
    let reserved = ReservedJob {
      lease: Lease {
        id: job.id,
        generation,
      },
      queue: job.name.clone(),
      payload: job.payload.clone(),
      headers: job.headers.clone(),
      attempt: job.attempt,
      lost: job.lost,
      waited: (job.run_after).map(|since| now.saturating_duration_since(since)),
    };
    inner.expiry.insert((until, job.id));
    inner.reserved.insert(
      job.id,
      Reserved {
        job,
        generation,
        until,
      },
    );
    Ok(Some(reserved))
  }

  async fn extend(&self, held: &Lease, lease: Duration) -> Result<(), BackendError> {
    let mut inner = self.inner.lock();
    let inner = &mut *inner;
    inner.reclaim(Instant::now());
    match inner.reserved.get_mut(&held.id) {
      Some(reserved) if reserved.generation == held.generation => {
        inner.expiry.remove(&(reserved.until, held.id));
        reserved.until = after(lease);
        inner.expiry.insert((reserved.until, held.id));
        Ok(())
      }
      _ => Err(BackendError::LeaseLost),
    }
  }

  async fn complete(&self, held: &Lease) -> Result<(), BackendError> {
    self.inner.lock().settle(held).map(drop)
  }

  async fn retry(&self, held: &Lease, delay: Duration, _error: &str) -> Result<(), BackendError> {
    self.put_back(held, |job| {
      job.attempt = job.attempt.saturating_add(1);
      (!delay.is_zero()).then(|| after(delay))
    })
  }

  async fn release(&self, held: &Lease) -> Result<(), BackendError> {
    self.put_back(held, |_| None)
  }

  async fn dead_letter(&self, held: &Lease, error: &str) -> Result<(), BackendError> {
    let mut inner = self.inner.lock();
    let job = inner.settle(held)?;
    let bytes = job.bytes();
    let attempts = job.attempt.saturating_add(1);
    let dead = job.into_dead(attempts, error.to_owned());
    inner.dead_letters.push(Arc::new(dead), bytes);
    Ok(())
  }

  async fn ready(&self, queues: &[String]) {
    loop {
      let mut changed = pin!(self.changed.notified());
      // Registered before the look, so that no push in between gets lost.
      changed.as_mut().enable();
      let next = self.inner.lock().next(queues);
      match next {
        Some(at) if at <= Instant::now() => return,
        Some(at) => {
          futures_util::future::select(changed, crate::rt::sleep_until(at)).await;
        }
        None => changed.await,
      }
    }
  }
}
