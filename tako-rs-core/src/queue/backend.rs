//! The contract of a store that keeps a queue's jobs outside the process, and [`MemoryBackend`],
//! which fulfils it in memory. Jobs run at least once, so their handlers must be idempotent.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use super::CapacityExceeded;
use super::JobHeaders;
pub use super::memory::MemoryBackend;
use crate::types::BoxError;

/// Identifies a job: a number, a UUID or any other 128 bits that its store knows it by.
// In halves, as a `u128` would align each job and the future of its handler to 16 bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId([u64; 2]);

impl JobId {
  pub const fn new(id: u128) -> Self {
    Self([(id >> 64) as u64, id as u64])
  }

  pub const fn get(self) -> u128 {
    (self.0[0] as u128) << 64 | self.0[1] as u128
  }
}

impl std::fmt::Display for JobId {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.get().fmt(f)
  }
}

impl std::fmt::Debug for JobId {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "JobId({self})")
  }
}

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PushOptions {
  /// A job with this key that waits in the same queue, for its first run or a retry, takes the
  /// place of the new one. A running job does not: what it has read may be out of date.
  pub dedup_key: Option<String>,
  /// How long the key counts from the push on, also while the job runs and after it ended. By
  /// default it counts while the job waits.
  pub dedup_for: Option<Duration>,
  /// Time from now, on the store's clock, before which the job must not run.
  pub delay: Option<Duration>,
  /// How long the [`Queue`](super::Queue) waits for room, or for a store that is down; by default
  /// not at all. A store need not look at it.
  pub wait: Option<Duration>,
  /// Goes with the job to its handler; a store keeps it next to the payload.
  pub headers: JobHeaders,
}

impl PushOptions {
  #[must_use]
  pub fn dedup_key(mut self, key: impl Into<String>) -> Self {
    self.dedup_key = Some(key.into());
    self
  }

  #[must_use]
  pub fn dedup_for(mut self, time: Duration) -> Self {
    self.dedup_for = Some(time);
    self
  }

  #[must_use]
  pub fn delay(mut self, delay: Duration) -> Self {
    self.delay = Some(delay);
    self
  }

  #[must_use]
  pub fn wait(mut self, wait: Duration) -> Self {
    self.wait = Some(wait);
    self
  }

  /// Replaces the headers. Their bytes count as payload for the limits of the queue.
  #[must_use]
  pub fn headers(mut self, headers: impl Into<JobHeaders>) -> Self {
    self.headers = headers.into();
    self
  }
}

/// What became of a pushed job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
  New(JobId),
  /// The waiting job with the same deduplication key.
  Duplicate(JobId),
}

impl Pushed {
  pub fn id(self) -> JobId {
    match self {
      Self::New(id) | Self::Duplicate(id) => id,
    }
  }
}

/// A worker's hold on a job, until it settles the job or the lease runs out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Lease {
  pub id: JobId,
  /// Differs between any two reservations of the job.
  pub generation: u64,
}

/// A job from [`QueueBackend::reserve`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ReservedJob {
  pub lease: Lease,
  pub queue: String,
  pub payload: Bytes,
  /// From [`PushOptions::headers`].
  pub headers: JobHeaders,
  /// How many runs of the job failed, by [`QueueBackend::retry`].
  pub attempt: u32,
  /// How many leases on it ran out, for example because their process ended.
  pub lost: u32,
  /// How long the job could have run already, if the store knows; for metrics.
  pub waited: Option<Duration>,
}

impl ReservedJob {
  /// The first run of a job without headers; set the other fields to what the store knows.
  #[must_use]
  pub fn new(lease: Lease, queue: impl Into<String>, payload: impl Into<Bytes>) -> Self {
    Self {
      lease,
      queue: queue.into(),
      payload: payload.into(),
      headers: JobHeaders::default(),
      attempt: 0,
      lost: 0,
      waited: None,
    }
  }
}

/// Stores the jobs of any number of queues, one for each job name. In a test,
/// `tako::stores::contract::queue_backend` checks a store for all that is asked of it here.
///
/// `complete`, `retry`, `release` and `dead_letter` settle a job. They and `extend` return
/// [`BackendError::LeaseLost`] if the lease ran out and the job went back to its queue, even if
/// nobody has reserved it since.
#[async_trait]
pub trait QueueBackend: Send + Sync + 'static {
  /// Stores a job; once this returns `Ok`, the job must not get lost.
  async fn push(
    &self,
    queue: &str,
    payload: Bytes,
    options: PushOptions,
  ) -> Result<Pushed, BackendError>;

  /// Takes one job that may run now out of any of `queues`, and leases it for `lease`. Jobs of
  /// one queue go in the order in which they became ready, as far as the store can tell.
  async fn reserve(
    &self,
    queues: &[String],
    lease: Duration,
  ) -> Result<Option<ReservedJob>, BackendError>;

  /// Makes the lease run out `lease` from now; workers call this while a handler runs.
  async fn extend(&self, held: &Lease, lease: Duration) -> Result<(), BackendError>;

  /// Removes a job that is done.
  async fn complete(&self, held: &Lease) -> Result<(), BackendError>;

  /// Puts a job whose run failed back, to run again after `delay`, and counts the attempt.
  async fn retry(&self, held: &Lease, delay: Duration, error: &str) -> Result<(), BackendError>;

  /// Puts a job that did not run back, to run at once.
  async fn release(&self, held: &Lease) -> Result<(), BackendError>;

  /// Sets a job aside for good, with the error of its last run.
  async fn dead_letter(&self, held: &Lease, error: &str) -> Result<(), BackendError>;

  /// Resolves when one of `queues` may have a job that can run, or earlier. Without it, idle
  /// workers look again at each [`poll_interval`](super::QueueBuilder::poll_interval).
  async fn ready(&self, _queues: &[String]) {
    std::future::pending::<()>().await;
  }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum BackendError {
  /// The store is full and did not take the job.
  Capacity(CapacityExceeded),
  /// The store was not reached, so nothing has changed.
  Unavailable(Arc<dyn std::error::Error + Send + Sync>),
  /// The answer was lost: the change may or may not have been made.
  Uncertain(Arc<dyn std::error::Error + Send + Sync>),
  /// The lease ran out, and the job may already be with another worker.
  LeaseLost,
}

impl BackendError {
  pub fn unavailable(error: impl Into<BoxError>) -> Self {
    Self::Unavailable(error.into().into())
  }

  pub fn uncertain(error: impl Into<BoxError>) -> Self {
    Self::Uncertain(error.into().into())
  }
}

impl std::fmt::Display for BackendError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Capacity(error) => error.fmt(f),
      Self::Unavailable(error) => write!(f, "queue store unavailable: {error}"),
      Self::Uncertain(error) => write!(f, "queue store did not confirm the change: {error}"),
      Self::LeaseLost => f.write_str("the lease on the job ran out"),
    }
  }
}

impl std::error::Error for BackendError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::Capacity(error) => Some(error),
      Self::Unavailable(error) | Self::Uncertain(error) => Some(error.as_ref()),
      Self::LeaseLost => None,
    }
  }
}

impl From<CapacityExceeded> for BackendError {
  fn from(error: CapacityExceeded) -> Self {
    Self::Capacity(error)
  }
}
