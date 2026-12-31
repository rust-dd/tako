use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::future::Either;
use futures_util::future::Ready;
use futures_util::future::ready;
use futures_util::future::select;

use super::CapacityExceeded;
use super::EnqueueError;
use super::JobEvent;
use super::JobId;
use super::PushOptions;
use super::Queue;
use super::QueueError;
use super::backend::Pushed;
use super::pending::PendingJob;
use super::pending::after;
use super::runtime::QueueInner;
#[cfg(feature = "signals")]
use crate::signals::Event;
#[cfg(feature = "signals")]
use crate::signals::Signal;
#[cfg(feature = "signals")]
use crate::signals::SignalArbiter;
#[cfg(feature = "signals")]
use crate::signals::app_signals;

type Enqueued<'a> =
  Either<Ready<Result<JobId, EnqueueError>>, BoxFuture<'a, Result<JobId, EnqueueError>>>;

impl Queue {
  /// Queues a job with a JSON `payload`; refused at once while the queue is full.
  pub async fn push(
    &self,
    name: impl Into<String>,
    payload: &(impl serde::Serialize + ?Sized),
  ) -> Result<JobId, EnqueueError> {
    let (name, payload) = (name.into(), |limit| serialize(payload, limit));
    self.enqueue(name, payload, PushOptions::default()).await
  }

  /// Like [`push`](Self::push), with a delay, a deduplication key or a wait for room.
  ///
  /// # Examples
  ///
  /// ```rust,no_run
  /// # use std::time::Duration;
  /// # use tako::queue::{EnqueueError, PushOptions, Queue};
  /// # async fn run(queue: &Queue) -> Result<(), EnqueueError> {
  /// let options = PushOptions::default()
  ///     .dedup_key("user-42")
  ///     .wait(Duration::from_secs(2));
  /// queue.push_with("reindex", &42, options).await?;
  /// # Ok(())
  /// # }
  /// ```
  pub async fn push_with(
    &self,
    name: impl Into<String>,
    payload: &(impl serde::Serialize + ?Sized),
    options: PushOptions,
  ) -> Result<JobId, EnqueueError> {
    let payload = |limit| serialize(payload, limit);
    self.enqueue(name.into(), payload, options).await
  }

  /// Queues a dead letter again, with its id and all of its retries. `false` if there is none
  /// with this id. One that is refused, as by a full queue, stays a dead letter.
  pub fn requeue_dead_letter(&self, id: JobId) -> Result<bool, EnqueueError> {
    let inner = &self.inner;
    let news = {
      let mut pending = inner.pending.lock();
      if inner.shutdown.load(Ordering::SeqCst) {
        return Err(QueueError::Shutdown.into());
      }
      let mut dead_letters = inner.dead_letters.lock();
      let Some(dead) = dead_letters.iter().find(|dead| dead.id == id).cloned() else {
        return Ok(false);
      };
      let bytes = dead.payload.len() + dead.headers.bytes();
      let permit = (inner.budget).reserve(bytes, &inner.limits, false)?;
      dead_letters.remove(|dead| dead.id == id);
      pending.push_ready(PendingJob {
        _permit: Some(permit),
        id,
        name: dead.name.clone(),
        payload: dead.payload.clone(),
        headers: dead.headers.clone(),
        attempt: 0,
        lost: 0,
        run_after: inner.observers.now(),
        dedup_key: None,
      });
      News::new(inner, &dead.name)
    };
    news.tell(inner, Ok(Pushed::New(id)))?;
    Ok(true)
  }

  /// Queues a job whose payload is JSON already.
  #[cfg(feature = "queue-cron")]
  pub(crate) async fn push_json(
    &self,
    name: &str,
    payload: Bytes,
    options: PushOptions,
  ) -> Result<JobId, EnqueueError> {
    (self.enqueue(name.to_owned(), |_| Ok(payload), options)).await
  }

  /// Adds a job at once if it stays in memory and need not wait. `payload` gets the most bytes
  /// that it may take.
  fn enqueue(
    &self,
    name: String,
    payload: impl FnOnce(Option<usize>) -> Result<Bytes, EnqueueError>,
    options: PushOptions,
  ) -> Enqueued<'_> {
    let inner = &*self.inner;
    let news = News::new(inner, &name);
    if inner.remote.is_none() && options.wait.is_none() {
      let pushed = inner.admit(name, payload, options, false);
      return Either::Left(ready(news.tell(inner, pushed)));
    }
    if inner.shutdown.load(Ordering::SeqCst) {
      let refused = Err(QueueError::Shutdown.into());
      return Either::Left(ready(news.tell(inner, refused)));
    }
    let limit = match inner.remote {
      Some(_) => None,
      None => inner.limits.payload_bytes,
    };
    let payload = payload(limit);
    Either::Right(Box::pin(async move {
      let pushed = match (payload, &inner.remote) {
        (Ok(payload), Some(remote)) => remote.push(inner, &name, payload, options).await,
        (Ok(payload), None) => inner.wait_for_room(&name, payload, options).await,
        (Err(error), _) => Err(error),
      };
      news.tell(inner, pushed)
    }))
  }
}

impl QueueInner {
  /// Admits a job, or finds the one that waits with its key. `first` is for the producer that is
  /// next in line.
  fn admit(
    &self,
    name: String,
    payload: impl FnOnce(Option<usize>) -> Result<Bytes, EnqueueError>,
    options: PushOptions,
    first: bool,
  ) -> Result<Pushed, EnqueueError> {
    // In parts, so that the compiler sees which of them a plain push has.
    let PushOptions {
      dedup_key,
      dedup_for,
      delay,
      wait: _,
      headers,
    } = options;
    if self.shutdown.load(Ordering::SeqCst) {
      return Err(QueueError::Shutdown.into());
    }
    let delayed = delay.is_some();
    let run_after = delay.map(after);
    // Jobs of all names wait in one queue, and a key is that of its name's jobs.
    let dedup_key = dedup_key.map(|key| Arc::<str>::from(format!("{name}\0{key}")));
    if let Some(key) = &dedup_key {
      let pending = self.pending.lock();
      if self.shutdown.load(Ordering::SeqCst) {
        return Err(QueueError::Shutdown.into());
      }
      if let Some(id) = pending.existing_id(key) {
        return Ok(Pushed::Duplicate(id));
      }
    }
    let payload = payload(self.limits.payload_bytes)?;
    let mut pending = self.pending.lock();
    if self.shutdown.load(Ordering::SeqCst) {
      return Err(QueueError::Shutdown.into());
    }
    if let Some(id) = dedup_key.as_ref().and_then(|key| pending.existing_id(key)) {
      return Ok(Pushed::Duplicate(id));
    }
    let bytes = payload.len() + headers.bytes();
    let permit = (self.budget).reserve(bytes, &self.limits, first)?;
    let id = JobId::new(self.next_id.fetch_add(1, Ordering::SeqCst).into());
    if let (Some(key), Some(time)) = (&dedup_key, dedup_for) {
      pending.hold(key.clone(), id, time);
    }
    let job = PendingJob {
      _permit: Some(permit),
      id,
      name,
      payload,
      headers,
      attempt: 0,
      lost: 0,
      run_after: run_after.or_else(|| self.observers.now()),
      dedup_key,
    };
    if delayed {
      pending.push(job);
    } else {
      pending.push_ready(job);
    }
    Ok(Pushed::New(id))
  }

  /// Admits a job once there is room and the producers that came earlier have theirs.
  async fn wait_for_room(
    &self,
    name: &str,
    payload: Bytes,
    options: PushOptions,
  ) -> Result<Pushed, EnqueueError> {
    let over = crate::rt::sleep_until(after(options.wait.unwrap_or_default()));
    let admit = |first| {
      let payload = payload.clone();
      self.admit(name.to_owned(), |_| Ok(payload), options.clone(), first)
    };
    let bytes = payload.len() + options.headers.bytes();
    let fits =
      self.limits.jobs != Some(0) && self.limits.payload_bytes.is_none_or(|limit| bytes <= limit);
    let refused = match admit(false) {
      Err(EnqueueError::Capacity(error)) if fits => error,
      ended => return ended,
    };
    let room = async {
      let turn = self.budget.turn().await;
      loop {
        match admit(true) {
          Err(EnqueueError::Capacity(_)) => turn.freed().await,
          ended => return ended,
        }
      }
    };
    match select(pin!(room), over).await {
      Either::Left((ended, _)) => ended,
      Either::Right(_) => Err(refused.into()),
    }
  }
}

/// Tells a worker, the listeners and the observers how a push ended.
struct News {
  #[cfg(feature = "signals")]
  signal: Option<Signal>,
  /// The job's name, if there are observers.
  observed: Option<String>,
}

impl News {
  fn new(inner: &QueueInner, name: &str) -> Self {
    Self {
      #[cfg(feature = "signals")]
      signal: (app_signals().hears(Event::JobQueued))
        .then(|| Signal::with_capacity(Event::JobQueued.id(), 2).meta("name", name.to_owned())),
      observed: inner.observers.any().then(|| name.to_owned()),
    }
  }

  fn tell(
    self,
    inner: &QueueInner,
    pushed: Result<Pushed, EnqueueError>,
  ) -> Result<JobId, EnqueueError> {
    if let Ok(Pushed::New(_)) = &pushed {
      inner.notify.notify_one();
    }
    #[cfg(feature = "signals")]
    if let (Some(signal), Ok(Pushed::New(id))) = (self.signal, &pushed) {
      // A dead letter may be queued again from a thread without a runtime.
      crate::rt::spawn_from_drop(SignalArbiter::emit_app(signal.meta("id", id.to_string())));
    }
    if let Some(name) = &self.observed {
      let event = match &pushed {
        Ok(Pushed::New(_)) => JobEvent::Queued,
        Ok(Pushed::Duplicate(_)) => JobEvent::Duplicate,
        Err(error) => JobEvent::Refused(error),
      };
      inner.observers.report(name, event);
    }
    pushed.map(Pushed::id)
  }
}

fn serialize(
  payload: &(impl serde::Serialize + ?Sized),
  limit: Option<usize>,
) -> Result<Bytes, EnqueueError> {
  let Some(limit) = limit else {
    return (serde_json::to_vec(payload).map(Bytes::from))
      .map_err(|error| QueueError::SerializeError(error.to_string()).into());
  };
  let mut writer = LimitedWriter {
    bytes: Vec::new(),
    limit,
    exceeded: false,
  };
  match serde_json::to_writer(&mut writer, payload) {
    Ok(()) => Ok(writer.bytes.into()),
    Err(_) if writer.exceeded => Err(CapacityExceeded::PayloadBytes { limit }.into()),
    Err(error) => Err(QueueError::SerializeError(error.to_string()).into()),
  }
}

struct LimitedWriter {
  bytes: Vec<u8>,
  limit: usize,
  exceeded: bool,
}

impl io::Write for LimitedWriter {
  fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
    if bytes.len() > self.limit - self.bytes.len() {
      self.exceeded = true;
      return Err(io::Error::other("payload exceeds queue capacity"));
    }
    let needed = self.bytes.len() + bytes.len();
    if needed > self.bytes.capacity() {
      let capacity = needed
        .max(self.bytes.capacity().saturating_mul(2))
        .min(self.limit);
      self.bytes.reserve_exact(capacity - self.bytes.len());
    }
    self.bytes.extend_from_slice(bytes);
    Ok(bytes.len())
  }

  fn flush(&mut self) -> io::Result<()> {
    Ok(())
  }
}
