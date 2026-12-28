//! What the metrics backends count of a queue's jobs.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use parking_lot::RwLock;
use tako_rs_core::queue::EnqueueError;
use tako_rs_core::queue::JobEvent;
use tako_rs_core::queue::JobReport;
use tako_rs_core::queue::Queue;
use tako_rs_core::queue::WeakQueue;

/// Default histogram buckets (seconds) for the times that jobs wait and run.
pub const DEFAULT_JOB_BUCKETS_SEC: &[f64] = &[
  0.001, 0.005, 0.025, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0, 1800.0,
];

/// Job names with series of their own. The others share one, since names can be made from data.
const NAMES: usize = 256;

/// The instruments of a metrics library. `labels` are the queue and the job.
pub(super) trait Jobs: Send + Sync + 'static {
  fn pushed(&self, labels: [&str; 2], outcome: &'static str);
  fn waited(&self, labels: [&str; 2], time: Duration);
  fn ran(&self, labels: [&str; 2], outcome: &'static str, time: Duration);
  fn dead(&self, labels: [&str; 2]);
}

/// What an export reads from a queue itself. Queues with the same label count as one.
#[derive(Default)]
pub(super) struct Level {
  /// By state: waiting, running and dead letters.
  pub(super) jobs: [(&'static str, i64); 3],
  pub(super) bytes: [(&'static str, i64); 2],
  pub(super) lag: Duration,
  pub(super) evictions: u64,
}

impl Level {
  fn add(&mut self, queue: &Queue) {
    let jobs = [
      ("waiting", queue.pending_count() as i64),
      ("running", queue.inflight_count() as i64),
      ("dead_letter", queue.dead_letter_count() as i64),
    ];
    let bytes = [
      ("outstanding", queue.outstanding_payload_bytes() as i64),
      ("dead_letter", queue.dead_letter_payload_bytes() as i64),
    ];
    for ((state, sum), (name, count)) in
      (self.jobs.iter_mut().chain(&mut self.bytes)).zip(jobs.into_iter().chain(bytes))
    {
      *state = name;
      *sum += count;
    }
    self.lag = self.lag.max(queue.lag().unwrap_or_default());
    self.evictions += queue.dead_letter_evictions();
  }
}

/// The queues whose metrics one registry or meter exports, with their labels.
#[derive(Clone, Default)]
pub(super) struct Queues(Arc<Mutex<Vec<(String, WeakQueue)>>>);

impl Queues {
  /// Of the queues that still exist, by label.
  pub(super) fn levels(&self) -> BTreeMap<String, Level> {
    let mut levels = BTreeMap::<String, Level>::new();
    self.0.lock().retain(|(label, queue)| {
      let queue = queue.upgrade();
      if let Some(queue) = &queue {
        levels.entry(label.clone()).or_default().add(queue);
      }
      queue.is_some()
    });
    levels
  }

  pub(super) fn observe(&self, jobs: &Arc<impl Jobs>, label: &str, queue: &Queue) {
    self.0.lock().push((label.to_owned(), queue.downgrade()));
    let (jobs, label) = (Arc::clone(jobs), label.to_owned());
    let names = RwLock::<HashSet<String>>::default();
    queue.observe(move |report| record(&*jobs, [&label, known(&names, report.name)], report));
  }
}

/// `name`, or `_OTHER` if there are too many names already.
fn known<'a>(names: &RwLock<HashSet<String>>, name: &'a str) -> &'a str {
  let full = {
    let names = names.read();
    if names.contains(name) {
      return name;
    }
    names.len() >= NAMES
  };
  if full {
    return "_OTHER";
  }
  names.write().insert(name.to_owned());
  name
}

fn record(jobs: &impl Jobs, labels: [&str; 2], report: &JobReport<'_>) {
  match report.event {
    JobEvent::Queued => jobs.pushed(labels, "queued"),
    JobEvent::Duplicate => jobs.pushed(labels, "duplicate"),
    JobEvent::Refused(EnqueueError::Capacity(_)) => jobs.pushed(labels, "full"),
    JobEvent::Refused(_) => jobs.pushed(labels, "failed"),
    JobEvent::Started {
      waited: Some(waited),
    } => jobs.waited(labels, waited),
    JobEvent::Completed { elapsed } => jobs.ran(labels, "completed", elapsed),
    JobEvent::Retried { elapsed } => jobs.ran(labels, "retried", elapsed),
    JobEvent::Lost { elapsed } => jobs.ran(labels, "lost", elapsed),
    JobEvent::DeadLetter { elapsed, .. } => {
      if let Some(elapsed) = elapsed {
        jobs.ran(labels, "dead_letter", elapsed);
      }
      jobs.dead(labels);
    }
    _ => {}
  }
}
