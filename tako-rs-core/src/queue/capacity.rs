use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::MutexGuard;
use tokio::sync::Notify;

use super::CapacityExceeded;
use super::QueueLimits;

#[derive(Default)]
struct Usage {
  jobs: usize,
  bytes: usize,
  /// What the first producer in line was refused for. Everyone else is, until it has its room.
  awaited: Option<CapacityExceeded>,
}

#[derive(Default)]
pub(crate) struct Budget {
  usage: Mutex<Usage>,
  /// Room that the first producer in line may take.
  freed: Notify,
  line: tokio::sync::Mutex<()>,
}

impl Budget {
  /// Jobs and their payload bytes.
  pub(crate) fn usage(&self) -> (usize, usize) {
    let usage = self.usage.lock();
    (usage.jobs, usage.bytes)
  }

  /// Takes room for a job. `first` is for the holder of the [`Turn`].
  pub(crate) fn reserve(
    self: &Arc<Self>,
    bytes: usize,
    limits: &QueueLimits,
    first: bool,
  ) -> Result<Permit, CapacityExceeded> {
    let mut usage = self.usage.lock();
    if let Some(error) = usage.awaited
      && !first
    {
      return Err(error);
    }
    let job_limit = limits.jobs.unwrap_or(usize::MAX);
    let byte_limit = limits.payload_bytes.unwrap_or(usize::MAX);
    let error = if usage.jobs >= job_limit {
      CapacityExceeded::Jobs { limit: job_limit }
    } else if usage.bytes > byte_limit || bytes > byte_limit - usage.bytes {
      CapacityExceeded::PayloadBytes { limit: byte_limit }
    } else {
      usage.jobs += 1;
      usage.bytes += bytes;
      return Ok(Permit {
        budget: self.clone(),
        bytes,
      });
    };
    if first {
      usage.awaited = Some(error);
    }
    Err(error)
  }

  /// Waits behind the producers that came earlier.
  pub(crate) async fn turn(&self) -> Turn<'_> {
    Turn {
      _line: self.line.lock().await,
      budget: self,
    }
  }

  /// Lets the first producer in line look again.
  pub(crate) fn wake(&self) {
    self.freed.notify_one();
  }
}

/// The first place in the line of producers that wait for room.
pub(crate) struct Turn<'a> {
  budget: &'a Budget,
  _line: MutexGuard<'a, ()>,
}

impl Turn<'_> {
  pub(crate) async fn freed(&self) {
    self.budget.freed.notified().await;
  }
}

impl Drop for Turn<'_> {
  fn drop(&mut self) {
    self.budget.usage.lock().awaited = None;
  }
}

pub(crate) struct Permit {
  budget: Arc<Budget>,
  bytes: usize,
}

impl Drop for Permit {
  fn drop(&mut self) {
    let mut usage = self.budget.usage.lock();
    usage.jobs -= 1;
    usage.bytes -= self.bytes;
    if usage.awaited.is_some() {
      self.budget.wake();
    }
  }
}
