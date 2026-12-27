use std::sync::Arc;

use parking_lot::Mutex;

use super::CapacityExceeded;
use super::QueueLimits;

#[derive(Default)]
struct Usage {
  jobs: usize,
  bytes: usize,
}

#[derive(Default)]
pub(crate) struct Budget(Mutex<Usage>);

impl Budget {
  pub(crate) fn usage(&self) -> (usize, usize) {
    let usage = self.0.lock();
    (usage.jobs, usage.bytes)
  }

  pub(crate) fn reserve(
    self: &Arc<Self>,
    bytes: usize,
    limits: &QueueLimits,
  ) -> Result<Permit, CapacityExceeded> {
    let mut usage = self.0.lock();
    let job_limit = limits.jobs.unwrap_or(usize::MAX);
    if usage.jobs >= job_limit {
      return Err(CapacityExceeded::Jobs { limit: job_limit });
    }
    let byte_limit = limits.payload_bytes.unwrap_or(usize::MAX);
    if usage.bytes > byte_limit || bytes > byte_limit - usage.bytes {
      return Err(CapacityExceeded::PayloadBytes { limit: byte_limit });
    }
    usage.jobs += 1;
    usage.bytes += bytes;
    Ok(Permit {
      budget: self.clone(),
      bytes,
    })
  }
}

pub(crate) struct Permit {
  budget: Arc<Budget>,
  bytes: usize,
}

impl Drop for Permit {
  fn drop(&mut self) {
    let mut usage = self.budget.0.lock();
    usage.jobs -= 1;
    usage.bytes -= self.bytes;
  }
}
