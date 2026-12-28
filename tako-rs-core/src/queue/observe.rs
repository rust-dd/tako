//! What happens to jobs, reported without the strings and the tasks that signals need.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use arc_swap::ArcSwap;

use super::DeadJob;
use super::EnqueueError;
use super::Queue;
use crate::server_support::guard;

/// What happened to a job. Each run that starts ends as `Completed`, `Retried`, `Lost` or
/// `DeadLetter`.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum JobEvent<'a> {
  /// A push queued it, or a dead letter was queued again.
  Queued,
  /// A push found a job with its key, and queued nothing.
  Duplicate,
  /// A push failed.
  Refused(&'a EnqueueError),
  /// A run starts, this long after the job could have run, if the queue or its store knows.
  Started { waited: Option<Duration> },
  /// The handler returned `Ok`.
  Completed { elapsed: Duration },
  /// The run failed, and there will be another one.
  Retried { elapsed: Duration },
  /// The run was cancelled or could not be settled, so the store hands the job out again.
  Lost { elapsed: Duration },
  /// It was set aside for good, after a run or without one.
  DeadLetter {
    job: &'a DeadJob,
    elapsed: Option<Duration>,
  },
}

/// A job of a [`Queue`], as [`Queue::observe`] reports it.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct JobReport<'a> {
  pub name: &'a str,
  pub event: JobEvent<'a>,
}

type Observer = Arc<dyn Fn(&JobReport<'_>) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Observers {
  list: ArcSwap<Vec<Observer>>,
  any: AtomicBool,
}

impl Observers {
  #[inline]
  pub(crate) fn any(&self) -> bool {
    self.any.load(Ordering::Acquire)
  }

  /// The time, if someone wants to know it.
  #[inline]
  pub(crate) fn now(&self) -> Option<Instant> {
    self.any().then(Instant::now)
  }

  #[inline]
  pub(crate) fn report(&self, name: &str, event: JobEvent<'_>) {
    if self.any() {
      self.call(&JobReport { name, event });
    }
  }

  #[cold]
  fn call(&self, report: &JobReport<'_>) {
    for observer in self.list.load().iter() {
      // Its panic would otherwise end a worker, and with it the whole queue.
      let _ = guard::catch("a queue observer", || observer(report));
    }
  }
}

impl Queue {
  /// Calls `observer` with what happens to the jobs that this process pushes or runs. It runs in
  /// the producer or the worker and must not block.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::queue::{JobEvent, Queue};
  ///
  /// let queue = Queue::new();
  /// queue.observe(|job| {
  ///     if let JobEvent::DeadLetter { job, .. } = job.event {
  ///         eprintln!("{} failed for good: {}", job.name, job.error);
  ///     }
  /// });
  /// ```
  pub fn observe<F>(&self, observer: F) -> &Self
  where
    F: Fn(&JobReport<'_>) + Send + Sync + 'static,
  {
    let observers = &self.inner.observers;
    let observer = Arc::new(observer) as Observer;
    observers.list.rcu(|list| {
      let mut list = Vec::clone(list);
      list.push(Arc::clone(&observer));
      list
    });
    observers.any.store(true, Ordering::Release);
    self
  }
}
