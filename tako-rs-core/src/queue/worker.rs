use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use futures_util::FutureExt;

use super::Job;
use super::JobEvent;
use super::QueueError;
#[cfg(feature = "signals")]
use super::emit_queue_signal;
use super::pending::PendingJob;
use super::runtime::Handler;
use super::runtime::QueueInner;
#[cfg(feature = "signals")]
use crate::signals::Event;

/// What a worker found in the queue.
enum Found {
  Job(PendingJob),
  /// Nothing to run yet; the next delayed job is due then.
  Nothing(Option<Instant>),
  Shutdown,
}

impl QueueInner {
  fn claim(&self) -> Found {
    let mut pending = self.pending.lock();
    if self.shutdown.load(Ordering::SeqCst) {
      return Found::Shutdown;
    }
    let deadline = pending.next_deadline();
    // Reading the clock costs a tenth of a small job.
    let job = match deadline {
      Some(_) => pending.pop_ready(Instant::now()),
      None => pending.pop_next(),
    };
    let Some(job) = job else {
      return Found::Nothing(deadline);
    };
    // Shutdown observes claimed jobs before it can acquire the same pending lock.
    self.inflight.fetch_add(1, Ordering::SeqCst);
    Found::Job(job)
  }

  /// The next job, once there is one; `None` after shutdown.
  async fn next_job(&self, waited: &mut bool) -> Option<PendingJob> {
    loop {
      if let Found::Job(job) = self.claim() {
        return Some(job);
      }
      let mut notified = pin!(self.notify.notified());
      // Registered before the second look, so enqueue and shutdown cannot lose a wake-up.
      notified.as_mut().enable();
      match self.claim() {
        Found::Job(job) => return Some(job),
        Found::Shutdown => return None,
        Found::Nothing(Some(deadline)) => {
          let _ = futures_util::future::select(notified, crate::rt::sleep_until(deadline)).await;
        }
        Found::Nothing(None) => notified.await,
      }
      *waited = true;
    }
  }
}

pub(crate) async fn worker_loop(inner: Arc<QueueInner>) {
  let mut processed = 0;
  loop {
    if processed == 64 {
      yield_now().await;
      processed = 0;
    }
    let mut waited = false;
    let Some(job) = inner.next_job(&mut waited).await else {
      break;
    };
    processed = if waited { 1 } else { processed + 1 };
    run(&inner, job).await;
  }
}

/// Ready futures need an explicit yield so a busy queue cannot starve I/O or shutdown.
pub(super) async fn yield_now() {
  let mut yielded = false;
  std::future::poll_fn(|cx| {
    if std::mem::replace(&mut yielded, true) {
      std::task::Poll::Ready(())
    } else {
      cx.waker().wake_by_ref();
      std::task::Poll::Pending
    }
  })
  .await;
}

/// Runs a job; `Err` after a panic.
pub(super) fn execute(
  handler: &Handler,
  job: Job,
) -> impl Future<Output = std::thread::Result<Result<(), QueueError>>> + Send {
  AssertUnwindSafe(async move { (handler.run)(job).await }).catch_unwind()
}

impl QueueInner {
  /// The error of a run and how many retries it may have, which is none after a panic.
  pub(super) fn judge(
    &self,
    result: std::thread::Result<Result<(), QueueError>>,
  ) -> Result<(), (QueueError, u32)> {
    match result {
      Ok(Ok(())) => Ok(()),
      Ok(Err(error)) => Err((error, self.retry_policy.max_retries())),
      Err(_) => Err((QueueError::HandlerError("job handler panicked".into()), 0)),
    }
  }
}

async fn run(inner: &QueueInner, job: PendingJob) {
  let (id, attempt) = (job.id, job.attempt);
  let handler = inner.handlers.read().get(&job.name).cloned();
  let mut inflight = Inflight {
    inner,
    job: Some(job),
    name: handler.as_ref().map(|handler| handler.name.as_str()),
    started: None,
  };
  let Some(handler) = &handler else {
    let name = &inflight.job.as_ref().unwrap().name;
    tracing::warn!("No handler for job '{name}', moving to DLQ");
    #[cfg(feature = "signals")]
    emit_queue_signal(Event::JobDeadLetter, name, id, attempt + 1).await;
    return inflight.dead_letter(attempt + 1, "no handler registered".into());
  };
  let name = handler.name.as_str();
  #[cfg(feature = "signals")]
  emit_queue_signal(Event::JobStarted, name, id, attempt).await;

  let job = inflight.lend();
  let result = inner.judge(execute(handler, job).await);
  let elapsed = inflight.started.map(|started| started.elapsed());
  let Err((error, max_retries)) = result else {
    inflight.job = None;
    drop(inflight);
    if let Some(elapsed) = elapsed {
      (inner.observers).report(name, JobEvent::Completed { elapsed });
    }
    #[cfg(feature = "signals")]
    emit_queue_signal(Event::JobCompleted, name, id, attempt).await;
    return;
  };
  #[cfg(feature = "signals")]
  emit_queue_signal(Event::JobFailed, name, id, attempt).await;

  let next_attempt = attempt + 1;
  if attempt >= max_retries {
    tracing::warn!(
      "Job '{name}' (id={id}) exhausted {max_retries} retries, moving to DLQ: {error}"
    );
    #[cfg(feature = "signals")]
    emit_queue_signal(Event::JobDeadLetter, name, id, next_attempt).await;
    return inflight.dead_letter(next_attempt, error.to_string());
  }

  let delay = inner.retry_policy.delay_for_attempt(attempt);
  tracing::debug!(
    "Job '{name}' (id={id}) failed (attempt {next_attempt}/{max_retries}), retrying in {delay:?}"
  );
  #[cfg(feature = "signals")]
  emit_queue_signal(Event::JobRetrying, name, id, next_attempt).await;
  let Some(run_after) = Instant::now().checked_add(delay) else {
    #[cfg(feature = "signals")]
    emit_queue_signal(Event::JobDeadLetter, name, id, next_attempt).await;
    let error = format!("retry delay cannot be represented: {error}");
    return inflight.dead_letter(next_attempt, error);
  };

  let mut job = inflight.take();
  job.attempt = next_attempt;
  job.run_after = Some(run_after);
  let dead = {
    let mut pending = inner.pending.lock();
    if inner.shutdown.load(Ordering::SeqCst) {
      inner.lifecycle.waiting.fetch_add(1, Ordering::SeqCst);
      let error = "queue shutdown before retry ran".into();
      Some(inner.dead_letter(job, next_attempt, error))
    } else {
      pending.push(job);
      None
    }
  };
  inner.notify.notify_one();
  if let Some(elapsed) = elapsed {
    let event = match &dead {
      Some(job) => JobEvent::DeadLetter {
        job,
        elapsed: Some(elapsed),
      },
      None => JobEvent::Retried { elapsed },
    };
    inner.observers.report(name, event);
  }
}

/// A claimed job, which becomes a dead letter if its worker is dropped before it is done.
struct Inflight<'a> {
  inner: &'a QueueInner,
  job: Option<PendingJob>,
  /// Of the job, once its handler has it.
  name: Option<&'a str>,
  /// When its run started, if there are observers.
  started: Option<Instant>,
}

impl Inflight<'_> {
  /// The job for its handler, which gets the name itself: `take` restores it from the handler's.
  fn lend(&mut self) -> Job {
    let job = self.job.as_mut().unwrap();
    if let Some(now) = self.inner.observers.now() {
      let waited = (job.run_after).map(|since| now.saturating_duration_since(since));
      (self.inner.observers).report(&job.name, JobEvent::Started { waited });
      self.started = Some(now);
    }
    Job {
      payload: job.payload.clone(),
      name: std::mem::take(&mut job.name),
      attempt: job.attempt,
      id: job.id,
      headers: job.headers.clone(),
    }
  }

  fn take(&mut self) -> PendingJob {
    let mut job = self.job.take().unwrap();
    if let Some(name) = self.name {
      name.clone_into(&mut job.name);
    }
    job
  }

  fn dead_letter(&mut self, attempts: u32, error: String) {
    let job = self.take();
    let dead = self.inner.dead_letter(job, attempts, error);
    let event = JobEvent::DeadLetter {
      job: &dead,
      elapsed: self.started.map(|started| started.elapsed()),
    };
    self.inner.observers.report(&dead.name, event);
  }
}

impl Drop for Inflight<'_> {
  fn drop(&mut self) {
    if let Some(job) = &self.job {
      let attempts = job.attempt + 1;
      self
        .inner
        .lifecycle
        .cancelled
        .fetch_add(1, Ordering::SeqCst);
      self.dead_letter(attempts, "job cancelled before completion".into());
    }
    self.inner.inflight.fetch_sub(1, Ordering::SeqCst);
  }
}
