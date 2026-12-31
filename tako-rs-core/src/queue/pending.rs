use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use bytes::Bytes;

use super::DeadJob;
use super::JobHeaders;
use super::backend::JobId;

pub(crate) fn after(delay: Duration) -> Instant {
  crate::rt::later(Instant::now(), delay)
}

pub(crate) struct PendingJob {
  pub(crate) _permit: Option<super::capacity::Permit>,
  pub(crate) id: JobId,
  pub(crate) name: String,
  pub(crate) payload: Bytes,
  pub(crate) headers: JobHeaders,
  pub(crate) attempt: u32,
  /// Leases that ran out; none do on jobs that never leave the process.
  pub(crate) lost: u32,
  /// When it may run, or since when it can, if that is known.
  pub(crate) run_after: Option<Instant>,
  pub(crate) dedup_key: Option<Arc<str>>,
}

impl PendingJob {
  /// What it counts for the limits on payloads.
  pub(crate) fn bytes(&self) -> usize {
    self.payload.len() + self.headers.bytes()
  }

  /// Gives the job's capacity back.
  pub(crate) fn into_dead(self, attempts: u32, error: String) -> DeadJob {
    DeadJob {
      id: self.id,
      name: self.name,
      payload: self.payload,
      headers: self.headers,
      attempts,
      error,
      failed_at: SystemTime::now(),
    }
  }
}

struct ScheduledJob {
  deadline: Instant,
  job: PendingJob,
}

impl PartialEq for ScheduledJob {
  fn eq(&self, other: &Self) -> bool {
    (self.deadline, self.job.id) == (other.deadline, other.job.id)
  }
}
impl Eq for ScheduledJob {}

impl PartialOrd for ScheduledJob {
  fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
    Some(self.cmp(other))
  }
}

impl Ord for ScheduledJob {
  fn cmp(&self, other: &Self) -> Ordering {
    (other.deadline, other.job.id).cmp(&(self.deadline, self.job.id))
  }
}

#[derive(Default)]
pub(crate) struct PendingQueue {
  ready: VecDeque<PendingJob>,
  delayed: BinaryHeap<ScheduledJob>,
  // Retries can overlap a newer job whose dedup window started after the claim.
  dedup: HashMap<Arc<str>, smallvec::SmallVec<[JobId; 1]>>,
  held: Held,
}

/// Keys that count for a time, whatever becomes of their job.
#[derive(Default)]
struct Held {
  keys: HashMap<Arc<str>, (JobId, Instant)>,
  ends: BTreeSet<(Instant, Arc<str>)>,
}

impl Held {
  fn sweep(&mut self, now: Instant) {
    while self.ends.first().is_some_and(|(end, _)| *end <= now) {
      let (_, key) = self.ends.pop_first().unwrap();
      self.keys.remove(&key);
    }
  }
}

impl PendingQueue {
  pub(crate) fn len(&self) -> usize {
    self.ready.len() + self.delayed.len()
  }

  pub(crate) fn is_empty(&self) -> bool {
    self.ready.is_empty() && self.delayed.is_empty()
  }

  pub(crate) fn existing_id(&self, key: &str) -> Option<JobId> {
    let waiting = self.dedup.get(key).and_then(|ids| ids.first().copied());
    waiting.or_else(|| {
      let (id, end) = self.held.keys.get(key)?;
      (*end > Instant::now()).then_some(*id)
    })
  }

  /// Lets `key` stand for the job `id` for `time`.
  pub(crate) fn hold(&mut self, key: Arc<str>, id: JobId, time: Duration) {
    self.held.sweep(Instant::now());
    let end = after(time);
    if let Some((_, old)) = self.held.keys.insert(key.clone(), (id, end)) {
      self.held.ends.remove(&(old, key.clone()));
    }
    self.held.ends.insert((end, key));
  }

  /// Without jobs and keys that still count.
  pub(crate) fn is_idle(&mut self, now: Instant) -> bool {
    self.held.sweep(now);
    self.is_empty() && self.held.keys.is_empty()
  }

  /// Adds a job that waits for its time, if it has one.
  pub(crate) fn push(&mut self, job: PendingJob) {
    let Some(deadline) = job.run_after else {
      return self.push_ready(job);
    };
    self.note_key(&job);
    self.delayed.push(ScheduledJob { deadline, job });
  }

  /// Adds a job that can run already.
  pub(crate) fn push_ready(&mut self, job: PendingJob) {
    self.note_key(&job);
    self.ready.push_back(job);
  }

  fn note_key(&mut self, job: &PendingJob) {
    if let Some(key) = &job.dedup_key {
      self.dedup.entry(key.clone()).or_default().push(job.id);
    }
  }

  pub(crate) fn pop_ready(&mut self, now: Instant) -> Option<PendingJob> {
    while self.delayed.peek().is_some_and(|job| job.deadline <= now) {
      self.ready.push_back(self.delayed.pop().unwrap().job);
    }
    self.pop_next()
  }

  /// The next job, leaving the delayed ones where they are.
  pub(crate) fn pop_next(&mut self) -> Option<PendingJob> {
    let job = self.ready.pop_front()?;
    if let Some(key) = &job.dedup_key {
      let remove = if let Some(ids) = self.dedup.get_mut(key) {
        ids.retain(|id| *id != job.id);
        ids.is_empty()
      } else {
        false
      };
      if remove {
        self.dedup.remove(key);
      }
    }
    Some(job)
  }

  pub(crate) fn next_deadline(&self) -> Option<Instant> {
    self.delayed.peek().map(|job| job.deadline)
  }

  /// Since when the next job can run, or from when on.
  pub(crate) fn ready_since(&self) -> Option<Instant> {
    let ready = self.ready.front().and_then(|job| job.run_after);
    ready.into_iter().chain(self.next_deadline()).min()
  }

  /// When the next job may run: now, if one is ready.
  pub(crate) fn next_run(&self) -> Option<Instant> {
    match self.ready.front() {
      Some(_) => Some(Instant::now()),
      None => self.next_deadline(),
    }
  }

  pub(crate) fn drain(&mut self) -> Vec<PendingJob> {
    self.dedup.clear();
    self.held = Held::default();
    self
      .ready
      .drain(..)
      .chain(self.delayed.drain().map(|scheduled| scheduled.job))
      .collect()
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use super::*;

  fn job(id: u128, deadline: Option<Instant>, key: Option<&str>) -> PendingJob {
    PendingJob {
      id: JobId::new(id),
      _permit: None,
      name: "test".into(),
      payload: Bytes::new(),
      headers: JobHeaders::default(),
      attempt: 0,
      lost: 0,
      run_after: deadline,
      dedup_key: key.map(Into::into),
    }
  }

  #[test]
  fn delayed_order_and_overlapping_retry_keys_are_preserved() {
    let now = Instant::now();
    let mut queue = PendingQueue::default();
    queue.push(job(1, Some(now + Duration::from_secs(20)), Some("same")));
    queue.push(job(2, None, Some("same")));
    queue.push(job(3, Some(now + Duration::from_secs(10)), None));
    assert_eq!(queue.pop_ready(now).unwrap().id, JobId::new(2));
    assert_eq!(queue.existing_id("same"), Some(JobId::new(1)));
    assert_eq!(queue.next_deadline(), Some(now + Duration::from_secs(10)));
    assert_eq!(
      queue.pop_ready(now + Duration::from_secs(15)).unwrap().id,
      JobId::new(3)
    );
    assert!(queue.pop_ready(now + Duration::from_secs(15)).is_none());
    assert_eq!(
      queue.pop_ready(now + Duration::from_secs(20)).unwrap().id,
      JobId::new(1)
    );
    assert_eq!(queue.existing_id("same"), None);
    assert!(queue.is_empty());
  }
}
