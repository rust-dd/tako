use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use parking_lot::Mutex;
use parking_lot::RwLock;
use tokio::sync::Notify;

use super::QueueLimits;
use super::RetryPolicy;
use super::backend::QueueBackend;
use super::lifecycle::Lifecycle;
use super::lifecycle::QueueOwner;
use super::observe::Observers;
use super::remote::Remote;
use super::retention::Retention;
use super::runtime::Queue;
use super::runtime::QueueInner;

const DAY: Duration = Duration::from_secs(86_400);

/// Configures a [`Queue`], from [`Queue::builder`].
pub struct QueueBuilder {
  pub(crate) workers: usize,
  pub(crate) retry: RetryPolicy,
  pub(crate) limits: QueueLimits,
  pub(crate) backend: Option<Arc<dyn QueueBackend>>,
  pub(crate) lease: Duration,
  pub(crate) poll_interval: Duration,
}

impl QueueBuilder {
  /// Number of worker tasks, at least 1 (default 4).
  pub fn workers(mut self, n: usize) -> Self {
    self.workers = n.max(1);
    self
  }

  /// Retry policy for failed jobs (default: none).
  pub fn retry(mut self, policy: RetryPolicy) -> Self {
    self.retry = policy;
    self
  }

  /// Limits of the jobs in memory; a [`backend`](Self::backend) has its own.
  pub fn limits(mut self, limits: QueueLimits) -> Self {
    self.limits = limits;
    self
  }

  /// Keeps the jobs in `backend` instead of in memory. Workers take jobs of the names that
  /// have a handler, and shutdown leaves the jobs that wait to other processes.
  pub fn backend(mut self, backend: Arc<dyn QueueBackend>) -> Self {
    self.backend = Some(backend);
    self
  }

  /// How long after a worker's process ends another one may take its job (default 60 s).
  /// Workers extend the lease while a handler runs, so jobs may take longer. At most a day.
  pub fn lease(mut self, lease: Duration) -> Self {
    self.lease = lease.clamp(Duration::from_millis(1), DAY);
    self
  }

  /// How often idle workers look for a job in a backend that does not announce them
  /// (default 1 s, at most a day).
  pub fn poll_interval(mut self, interval: Duration) -> Self {
    self.poll_interval = interval.clamp(Duration::from_millis(1), DAY);
    self
  }

  /// Builds the queue; it runs jobs only after [`Queue::start`].
  pub fn build(self) -> Queue {
    let remote = self.backend.map(|backend| Remote {
      backend,
      lease: self.lease,
      poll_interval: self.poll_interval,
      names: RwLock::default(),
    });
    let inner = Arc::new(QueueInner {
      remote,
      pending: Mutex::default(),
      limits: self.limits,
      budget: Arc::default(),
      handlers: RwLock::default(),
      dead_letters: Mutex::new(Retention::new(self.limits)),
      notify: Notify::new(),
      next_id: AtomicU64::new(1),
      num_workers: self.workers,
      retry_policy: self.retry,
      shutdown: AtomicBool::new(false),
      inflight: AtomicU64::new(0),
      lifecycle: Lifecycle::default(),
      observers: Observers::default(),
    });
    Queue {
      owner: Arc::new(QueueOwner(Arc::downgrade(&inner))),
      inner,
    }
  }
}
