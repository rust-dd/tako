//! Trait for a job broker outside the process, plus the in-memory [`MemoryBackend`].
//! [`Queue`](super::Queue) keeps its own storage; the cron scheduler pushes through this trait.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use parking_lot::Mutex;

use super::CapacityExceeded;
use super::QueueLimits;
use super::capacity::Budget;
use super::capacity::Permit;
use super::retention::Retention;
use crate::types::BuildHasher;

/// Job identifier returned by [`QueueBackend::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);

#[derive(Debug, Clone, Default)]
pub struct PushOptions {
  /// A push whose key is still active is coalesced into the existing job.
  pub dedup_key: Option<String>,
  /// Earliest time the job may run.
  pub run_after: Option<Instant>,
  /// Attempt number to record, for retries that push the job again.
  pub attempt: u32,
}

/// Reserved job returned by [`QueueBackend::reserve`].
#[derive(Debug, Clone)]
pub struct ReservedJob {
  pub id: JobId,
  pub queue: String,
  pub payload: Vec<u8>,
  pub attempt: u32,
}

/// Job broker; async because real brokers are remote.
#[async_trait]
pub trait QueueBackend: Send + Sync + 'static {
  async fn push(
    &self,
    queue: &str,
    payload: &[u8],
    opts: PushOptions,
  ) -> Result<JobId, BackendError>;

  /// Takes the oldest job of `queue` whose `run_after` has passed.
  async fn reserve(&self, queue: &str) -> Result<Option<ReservedJob>, BackendError>;

  /// Marks a reserved job done: no retry, no dead letter.
  async fn complete(&self, id: JobId) -> Result<(), BackendError>;

  /// Requeues a reserved job to run at `retry_at`, or at once.
  async fn fail(&self, id: JobId, retry_at: Option<Instant>) -> Result<(), BackendError>;

  /// Moves a reserved job to the dead letter queue for good.
  async fn dead_letter(&self, id: JobId) -> Result<(), BackendError>;
}

#[derive(Debug, Clone)]
pub enum BackendError {
  /// The transport (Redis, Postgres, …) returned an error.
  Transport(String),
  /// No reserved job has this id.
  NotFound,
}

impl std::fmt::Display for BackendError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Transport(e) => write!(f, "queue transport error: {e}"),
      Self::NotFound => write!(f, "job not found"),
    }
  }
}

impl std::error::Error for BackendError {}

/// In-process [`QueueBackend`] for tests and single-node use, unbounded unless
/// [`with_max_pending`](Self::with_max_pending) caps it.
#[derive(Default)]
pub struct MemoryBackend {
  inner: Mutex<MemoryInner>,
  budget: Arc<Budget>,
  next_id: std::sync::atomic::AtomicU64,
  max_pending: Option<usize>,
}

/// Empty queues kept for their next job. Names can be unbounded, so not all of them are.
const IDLE_QUEUES: usize = 64;

#[derive(Default)]
struct MemoryInner {
  /// By name; at most [`IDLE_QUEUES`] of them stay once they are empty.
  queues: HashMap<String, Waiting, BuildHasher>,
  pending: usize,
  /// Numbers pending jobs in the order they arrived; a retry arrives anew.
  arrivals: u64,
  reserved: HashMap<JobId, MemoryJob, BuildHasher>,
  dlq: Retention<MemoryJob>,
  /// A key lives until `complete` or `dead_letter`, so a duplicate pushed while the job
  /// waits for a retry is still coalesced.
  dedup: HashSet<String, BuildHasher>,
}

/// The pending jobs of one queue, each with the number of its arrival.
#[derive(Default)]
struct Waiting {
  ready: VecDeque<(u64, MemoryJob)>,
  delayed: BTreeMap<(Instant, u64), MemoryJob>,
  /// Delayed jobs whose time has come.
  due: BTreeMap<u64, MemoryJob>,
}

impl Waiting {
  /// Takes the oldest job that may run at `now`.
  fn pop(&mut self, now: impl FnOnce() -> Instant) -> Option<MemoryJob> {
    if !self.delayed.is_empty() {
      let now = now();
      while let Some(next) = self.delayed.first_entry()
        && next.key().0 <= now
      {
        let ((_, arrival), job) = next.remove_entry();
        self.due.insert(arrival, job);
      }
    }
    if let Some(due) = self.due.first_entry()
      && (self.ready.front()).is_none_or(|(arrival, _)| due.key() < arrival)
    {
      return Some(due.remove());
    }
    self.ready.pop_front().map(|(_, job)| job)
  }

  fn is_empty(&self) -> bool {
    self.ready.is_empty() && self.delayed.is_empty() && self.due.is_empty()
  }
}

impl MemoryInner {
  fn push(&mut self, queue: &str, job: MemoryJob, run_after: Option<Instant>) {
    self.arrivals += 1;
    self.pending += 1;
    let waiting = match self.queues.get_mut(queue) {
      Some(waiting) => waiting,
      None => self.queues.entry(queue.to_string()).or_default(),
    };
    if let Some(at) = run_after {
      waiting.delayed.insert((at, self.arrivals), job);
    } else {
      waiting.ready.push_back((self.arrivals, job));
    }
  }

  fn pop(&mut self, queue: &str) -> Option<MemoryJob> {
    let waiting = self.queues.get_mut(queue)?;
    let job = waiting.pop(Instant::now)?;
    if waiting.is_empty() && self.queues.len() > IDLE_QUEUES {
      self.queues.remove(queue);
    }
    self.pending -= 1;
    Some(job)
  }
}

struct MemoryJob {
  permit: Option<Permit>,
  id: JobId,
  queue: String,
  payload: Vec<u8>,
  attempt: u32,
  dedup_key: Option<String>,
}

impl MemoryBackend {
  pub fn new() -> Self {
    Self::default()
  }

  /// Caps pending jobs; a retry at capacity returns an error and stays reserved.
  #[must_use]
  pub fn with_max_pending(mut self, max: usize) -> Self {
    self.max_pending = Some(max);
    self
  }

  /// Limits apply across all queue names.
  pub fn with_limits(mut self, limits: QueueLimits) -> Self {
    self.budget.set_limits(limits);
    self.inner.get_mut().dlq.set_limits(limits);
    self
  }

  /// Enqueues without waiting for capacity, returning the exhausted limit on failure.
  #[allow(
    clippy::unused_async_trait_impl,
    reason = "enqueue only when the future is polled"
  )]
  pub async fn try_push(
    &self,
    queue: &str,
    payload: &[u8],
    opts: PushOptions,
  ) -> Result<JobId, CapacityExceeded> {
    let mut inner = self.inner.lock();
    if opts
      .dedup_key
      .as_ref()
      .is_some_and(|key| inner.dedup.contains(key))
    {
      return Ok(JobId(0));
    }
    if let Some(limit) = self.max_pending
      && inner.pending >= limit
    {
      return Err(CapacityExceeded::Jobs { limit });
    }
    let permit = self.budget.reserve(payload.len())?;
    let id = JobId(
      self
        .next_id
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1,
    );
    if let Some(key) = &opts.dedup_key {
      inner.dedup.insert(key.clone());
    }
    let job = MemoryJob {
      permit: Some(permit),
      id,
      queue: queue.to_string(),
      payload: payload.to_vec(),
      attempt: opts.attempt,
      dedup_key: opts.dedup_key,
    };
    inner.push(queue, job, opts.run_after);
    Ok(id)
  }
}

#[async_trait]
impl QueueBackend for MemoryBackend {
  async fn push(
    &self,
    queue: &str,
    payload: &[u8],
    opts: PushOptions,
  ) -> Result<JobId, BackendError> {
    self.try_push(queue, payload, opts).await.map_err(|error| {
      BackendError::Transport(match error {
        CapacityExceeded::Jobs { .. } => "queue full".into(),
        CapacityExceeded::PayloadBytes { .. } => error.to_string(),
      })
    })
  }

  async fn reserve(&self, queue: &str) -> Result<Option<ReservedJob>, BackendError> {
    let mut inner = self.inner.lock();
    let Some(job) = inner.pop(queue) else {
      return Ok(None);
    };
    let reserved = ReservedJob {
      id: job.id,
      queue: job.queue.clone(),
      payload: job.payload.clone(),
      attempt: job.attempt,
    };
    inner.reserved.insert(job.id, job);
    Ok(Some(reserved))
  }

  async fn complete(&self, id: JobId) -> Result<(), BackendError> {
    let mut inner = self.inner.lock();
    let job = inner.reserved.remove(&id).ok_or(BackendError::NotFound)?;
    if let Some(key) = job.dedup_key {
      inner.dedup.remove(&key);
    }
    Ok(())
  }

  async fn fail(&self, id: JobId, retry_at: Option<Instant>) -> Result<(), BackendError> {
    let mut inner = self.inner.lock();
    if !inner.reserved.contains_key(&id) {
      return Err(BackendError::NotFound);
    }
    if let Some(limit) = self.max_pending
      && inner.pending >= limit
    {
      return Err(BackendError::Transport(
        CapacityExceeded::Jobs { limit }.to_string(),
      ));
    }
    let mut job = inner.reserved.remove(&id).unwrap();
    job.attempt = job.attempt.saturating_add(1);
    let queue = job.queue.clone();
    inner.push(&queue, job, retry_at);
    Ok(())
  }

  async fn dead_letter(&self, id: JobId) -> Result<(), BackendError> {
    let mut inner = self.inner.lock();
    let mut job = inner.reserved.remove(&id).ok_or(BackendError::NotFound)?;
    if let Some(key) = job.dedup_key.as_ref() {
      inner.dedup.remove(key);
    }
    drop(job.permit.take());
    let bytes = job.payload.len();
    inner.dlq.push(job, bytes);
    Ok(())
  }
}

impl MemoryBackend {
  /// Dead-lettered jobs as `(id, queue, payload, attempt)`.
  pub fn dead_letters(&self) -> Vec<(JobId, String, Vec<u8>, u32)> {
    self
      .inner
      .lock()
      .dlq
      .iter()
      .map(|j| (j.id, j.queue.clone(), j.payload.clone(), j.attempt))
      .collect()
  }

  /// Pending jobs across every queue.
  pub fn pending_count(&self) -> usize {
    self.inner.lock().pending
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
    self.inner.lock().dlq.bytes()
  }

  /// Dead letters discarded by retention limits since the backend was built.
  pub fn dead_letter_evictions(&self) -> u64 {
    self.inner.lock().dlq.evictions()
  }

  /// Active dedup keys; steady growth means jobs never reach `complete` or `dead_letter`.
  pub fn dedup_size(&self) -> usize {
    self.inner.lock().dedup.len()
  }

  /// Drops a dedup key so the next push with it enqueues; `true` if the key was active.
  pub fn purge_dedup_key(&self, key: &str) -> bool {
    self.inner.lock().dedup.remove(key)
  }
}
