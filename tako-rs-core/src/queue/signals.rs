use super::backend::JobId;
use crate::signals::Event;
use crate::signals::Signal;
use crate::signals::SignalArbiter;
use crate::signals::app_signals;

/// Ids of the signals the queue emits on the app arbiter.
pub mod signal_ids {
  pub const QUEUE_JOB_QUEUED: &str = "queue.job.queued";
  pub const QUEUE_JOB_STARTED: &str = "queue.job.started";
  pub const QUEUE_JOB_COMPLETED: &str = "queue.job.completed";
  pub const QUEUE_JOB_FAILED: &str = "queue.job.failed";
  pub const QUEUE_JOB_RETRYING: &str = "queue.job.retrying";
  pub const QUEUE_JOB_DEAD_LETTER: &str = "queue.job.dead_letter";
}

pub(crate) async fn emit_queue_signal(event: Event, name: &str, job_id: JobId, attempt: u32) {
  if !app_signals().hears(event) {
    return;
  }
  SignalArbiter::emit_app(
    Signal::with_capacity(event.id(), 3)
      .meta("name", name)
      .meta("id", job_id.to_string())
      .meta("attempt", attempt.to_string()),
  )
  .await;
}
