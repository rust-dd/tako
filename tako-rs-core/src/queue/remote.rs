//! Workers of a queue whose jobs are in a [`QueueBackend`].

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use bytes::Bytes;
use futures_util::future::Either;
use futures_util::future::select;
use parking_lot::RwLock;

use super::DeadJob;
use super::EnqueueError;
use super::Job;
use super::JobEvent;
use super::QueueError;
use super::backend::BackendError;
use super::backend::Lease;
use super::backend::PushOptions;
use super::backend::Pushed;
use super::backend::QueueBackend;
use super::backend::ReservedJob;
#[cfg(feature = "signals")]
use super::emit_queue_signal;
use super::pending::after;
use super::runtime::QueueInner;
use super::worker::execute;
use super::worker::yield_now;
#[cfg(feature = "signals")]
use crate::signals::Event;

/// Leases of a job that may run out before it is set aside: it may be what ends its workers.
const MAX_LOST: u32 = 5;
const FIRST_PAUSE: Duration = Duration::from_millis(100);
const MAX_PAUSE: Duration = Duration::from_secs(30);

pub(crate) struct Remote {
  pub(crate) backend: Arc<dyn QueueBackend>,
  pub(crate) lease: Duration,
  pub(crate) poll_interval: Duration,
  /// The names that have a handler; jobs of other names are left to other processes.
  pub(crate) names: RwLock<Arc<[String]>>,
}

/// How a run ended for the store.
enum Settle {
  Complete,
  Retry(Duration, String),
  Release,
  DeadLetter(String),
}

pub(crate) async fn worker_loop(inner: Arc<QueueInner>) {
  let Some(remote) = &inner.remote else {
    return;
  };
  let mut pause = FIRST_PAUSE;
  while !inner.shutdown.load(Ordering::SeqCst) {
    let names = Arc::clone(&remote.names.read());
    if names.is_empty() {
      inner.idle(std::future::pending::<()>()).await;
      continue;
    }
    match remote.backend.reserve(&names, remote.lease).await {
      Ok(Some(job)) => {
        pause = FIRST_PAUSE;
        let mut inflight = Inflight::new(&inner, &job.queue);
        run(&inner, remote, &job, &mut inflight).await;
        inflight.ended = true;
        drop(inflight);
        yield_now().await;
      }
      Ok(None) => {
        pause = FIRST_PAUSE;
        let ready = pin!(remote.backend.ready(&names));
        let poll = crate::rt::sleep(remote.poll_interval);
        inner.idle(select(ready, poll)).await;
      }
      Err(error) => {
        tracing::error!("queue store failed to reserve a job, next try in {pause:?}: {error}");
        inner.pause(pause).await;
        pause = (pause * 2).min(MAX_PAUSE);
      }
    }
  }
}

impl QueueInner {
  /// Waits for `wake`, a job from this process, a new handler, or shutdown.
  async fn idle<T>(&self, wake: impl Future<Output = T>) {
    let mut notified = pin!(self.notify.notified());
    // Registered before the look, so that no shutdown in between gets lost.
    notified.as_mut().enable();
    if !self.shutdown.load(Ordering::SeqCst) {
      select(notified, pin!(wake)).await;
    }
  }

  /// Sleeps for `duration` or until shutdown.
  async fn pause(&self, duration: Duration) {
    let until = Instant::now() + duration;
    while !self.shutdown.load(Ordering::SeqCst) && Instant::now() < until {
      self.idle(crate::rt::sleep_until(until)).await;
    }
  }
}

async fn run(inner: &QueueInner, remote: &Remote, job: &ReservedJob, inflight: &mut Inflight<'_>) {
  let (held, attempt) = (job.lease, job.attempt);
  let (name, id) = (job.queue.as_str(), held.id);
  let handler = inner.handlers.read().get(name).cloned();
  let Some(handler) = handler.filter(|_| !inner.shutdown.load(Ordering::SeqCst)) else {
    remote.settle(&held, Settle::Release).await;
    return;
  };
  if job.lost > MAX_LOST {
    let error = format!("{} leases on the job ran out", job.lost);
    tracing::warn!("Job '{name}' (id={id}) moves to DLQ: {error}");
    #[cfg(feature = "signals")]
    emit_queue_signal(Event::JobDeadLetter, name, id, attempt + 1).await;
    let dead = dead_job(job, attempt + 1, &error);
    if remote.settle(&held, Settle::DeadLetter(error)).await {
      let event = JobEvent::DeadLetter {
        job: &dead,
        elapsed: None,
      };
      inner.observers.report(name, event);
    }
    return;
  }
  #[cfg(feature = "signals")]
  emit_queue_signal(Event::JobStarted, name, id, attempt).await;

  inflight.start(job.waited);
  let work = execute(
    &handler,
    Job {
      payload: job.payload.clone(),
      name: job.queue.clone(),
      attempt,
      id,
      headers: job.headers.clone(),
    },
  );
  let result = match select(pin!(work), pin!(remote.keep(&held))).await {
    Either::Left((result, _)) => inner.judge(result),
    Either::Right(((), _)) => {
      tracing::warn!("Job '{name}' (id={id}) is cancelled: its lease ran out");
      return inflight.lost();
    }
  };
  inflight.stop();
  let Err((error, max_retries)) = result else {
    let stored = remote.settle(&held, Settle::Complete).await;
    inflight.end(stored, |elapsed| JobEvent::Completed { elapsed });
    #[cfg(feature = "signals")]
    emit_queue_signal(Event::JobCompleted, name, id, attempt).await;
    return;
  };
  #[cfg(feature = "signals")]
  emit_queue_signal(Event::JobFailed, name, id, attempt).await;

  let next_attempt = attempt.saturating_add(1);
  if attempt >= max_retries {
    tracing::warn!(
      "Job '{name}' (id={id}) exhausted {max_retries} retries, moving to DLQ: {error}"
    );
    #[cfg(feature = "signals")]
    emit_queue_signal(Event::JobDeadLetter, name, id, next_attempt).await;
    let error = error.to_string();
    let dead = dead_job(job, next_attempt, &error);
    let stored = remote.settle(&held, Settle::DeadLetter(error)).await;
    return inflight.end(stored, |elapsed| JobEvent::DeadLetter {
      job: &dead,
      elapsed: Some(elapsed),
    });
  }
  let delay = inner.retry_policy.delay_for_attempt(attempt);
  tracing::debug!(
    "Job '{name}' (id={id}) failed (attempt {next_attempt}/{max_retries}), retrying in {delay:?}"
  );
  #[cfg(feature = "signals")]
  emit_queue_signal(Event::JobRetrying, name, id, next_attempt).await;
  let stored = remote
    .settle(&held, Settle::Retry(delay, error.to_string()))
    .await;
  inflight.end(stored, |elapsed| JobEvent::Retried { elapsed });
}

/// What the observers get; the store keeps its own.
fn dead_job(job: &ReservedJob, attempts: u32, error: &str) -> DeadJob {
  DeadJob {
    id: job.lease.id,
    name: job.queue.clone(),
    payload: job.payload.clone(),
    headers: job.headers.clone(),
    attempts,
    error: error.to_owned(),
    failed_at: SystemTime::now(),
  }
}

/// The store's answer, which nobody waits for once the lease is over.
async fn answer_by(
  until: Instant,
  answer: impl Future<Output = Result<(), BackendError>>,
) -> Result<(), BackendError> {
  match select(pin!(answer), pin!(crate::rt::sleep_until(until))).await {
    Either::Left((answer, _)) => answer,
    Either::Right(_) => Err(BackendError::uncertain("no answer within the lease")),
  }
}

impl Remote {
  /// Pushes a job, again and again while the store is full or down and `options.wait` allows.
  pub(crate) async fn push(
    &self,
    inner: &QueueInner,
    name: &str,
    payload: Bytes,
    options: PushOptions,
  ) -> Result<Pushed, EnqueueError> {
    let until = after(options.wait.unwrap_or_default());
    let mut pause = FIRST_PAUSE;
    loop {
      let pushed = self.backend.push(name, payload.clone(), options.clone());
      let error = match pushed.await {
        Err(error @ (BackendError::Capacity(_) | BackendError::Unavailable(_))) => error,
        // If the store has the job after all, the key brings its id.
        Err(error @ BackendError::Uncertain(_))
          if options.dedup_key.is_some() && options.dedup_for.is_some() =>
        {
          error
        }
        ended => return Ok(ended?),
      };
      let left = until.saturating_duration_since(Instant::now());
      if left.is_zero() {
        return Err(error.into());
      }
      crate::rt::sleep(pause.min(left)).await;
      if inner.shutdown.load(Ordering::SeqCst) {
        return Err(QueueError::Shutdown.into());
      }
      pause = (pause * 2).min(Duration::from_secs(1));
    }
  }

  /// Extends the lease again and again; returns once it is lost.
  async fn keep(&self, held: &Lease) {
    let mut until = Instant::now() + self.lease;
    loop {
      crate::rt::sleep(self.lease / 3).await;
      let extended = Instant::now() + self.lease;
      match answer_by(until, self.backend.extend(held, self.lease)).await {
        Ok(()) => until = extended,
        Err(BackendError::LeaseLost) => return,
        Err(error) if Instant::now() < until => {
          tracing::warn!(
            "queue store failed to extend the lease on job {}: {error}",
            held.id
          );
        }
        Err(_) => return,
      }
    }
  }

  /// Tells the store how the run ended, again and again until the lease runs out. `false` if
  /// the store may not know it.
  async fn settle(&self, held: &Lease, end: Settle) -> bool {
    let until = Instant::now() + self.lease;
    let mut pause = FIRST_PAUSE;
    loop {
      let settled = match &end {
        Settle::Complete => self.backend.complete(held),
        Settle::Retry(delay, error) => self.backend.retry(held, *delay, error),
        Settle::Release => self.backend.release(held),
        Settle::DeadLetter(error) => self.backend.dead_letter(held, error),
      };
      let Err(error) = answer_by(until, settled).await else {
        return true;
      };
      if matches!(error, BackendError::LeaseLost) || Instant::now() + pause >= until {
        tracing::error!(
          "job {} may run again, its end was not stored: {error}",
          held.id
        );
        return false;
      }
      crate::rt::sleep(pause).await;
      pause *= 2;
    }
  }
}

/// A reserved job, which is cancelled if its worker is dropped before it is done.
struct Inflight<'a> {
  inner: &'a QueueInner,
  name: &'a str,
  ended: bool,
  /// When its run started, if there are observers.
  started: Option<Instant>,
  elapsed: Option<Duration>,
}

impl<'a> Inflight<'a> {
  fn new(inner: &'a QueueInner, name: &'a str) -> Self {
    inner.inflight.fetch_add(1, Ordering::SeqCst);
    Self {
      inner,
      name,
      ended: false,
      started: None,
      elapsed: None,
    }
  }

  fn start(&mut self, waited: Option<Duration>) {
    self.started = self.inner.observers.now();
    if self.started.is_some() {
      (self.inner.observers).report(self.name, JobEvent::Started { waited });
    }
  }

  /// The handler is done, but the store does not know it yet.
  fn stop(&mut self) {
    self.elapsed = self.started.map(|started| started.elapsed());
  }

  fn end<'e>(&mut self, stored: bool, event: impl FnOnce(Duration) -> JobEvent<'e>) {
    if !stored {
      return self.lost();
    }
    if self.started.take().is_some()
      && let Some(elapsed) = self.elapsed
    {
      self.inner.observers.report(self.name, event(elapsed));
    }
  }

  fn lost(&mut self) {
    if let Some(started) = self.started.take() {
      let elapsed = self.elapsed.unwrap_or_else(|| started.elapsed());
      (self.inner.observers).report(self.name, JobEvent::Lost { elapsed });
    }
  }
}

impl Drop for Inflight<'_> {
  fn drop(&mut self) {
    if !self.ended {
      (self.inner.lifecycle.cancelled).fetch_add(1, Ordering::SeqCst);
      self.lost();
    }
    self.inner.inflight.fetch_sub(1, Ordering::SeqCst);
  }
}
