use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::future::Either;
use futures_util::future::Ready;
use futures_util::future::ready;

use super::CapacityExceeded;
use super::EnqueueError;
use super::Queue;
use super::QueueError;
use super::backend::JobId;
use super::backend::PushOptions;
use super::backend::Pushed;
use super::pending::PendingJob;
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
  /// Capacity failures use `HandlerError`; [`Self::try_push`] returns a typed error.
  pub async fn push(
    &self,
    name: impl Into<String>,
    payload: &(impl serde::Serialize + ?Sized),
  ) -> Result<JobId, QueueError> {
    self.try_push(name, payload).await.map_err(Into::into)
  }

  /// Queues a JSON payload without waiting for capacity to become available.
  pub async fn try_push(
    &self,
    name: impl Into<String>,
    payload: &(impl serde::Serialize + ?Sized),
  ) -> Result<JobId, EnqueueError> {
    let payload = |limit| serialize(payload, limit);
    self
      .enqueue(name.into(), payload, PushOptions::default())
      .await
  }

  /// Like [`Self::push`], but no worker picks the job up before `delay` elapses.
  pub async fn push_delayed(
    &self,
    name: impl Into<String>,
    payload: &(impl serde::Serialize + ?Sized),
    delay: Duration,
  ) -> Result<JobId, QueueError> {
    self
      .try_push_delayed(name, payload, delay)
      .await
      .map_err(Into::into)
  }

  /// Reserves capacity immediately for a job that becomes ready after `delay`.
  pub async fn try_push_delayed(
    &self,
    name: impl Into<String>,
    payload: &(impl serde::Serialize + ?Sized),
    delay: Duration,
  ) -> Result<JobId, EnqueueError> {
    let payload = |limit| serialize(payload, limit);
    let options = PushOptions::default().delay(delay);
    self.enqueue(name.into(), payload, options).await
  }

  /// Returns the id of a waiting job of the same name and `dedup_key`, if there is one.
  pub async fn push_dedup(
    &self,
    name: impl Into<String>,
    payload: &(impl serde::Serialize + ?Sized),
    dedup_key: impl Into<String>,
  ) -> Result<JobId, QueueError> {
    self
      .try_push_dedup(name, payload, dedup_key)
      .await
      .map_err(Into::into)
  }

  /// Like [`Self::push_dedup`]; a duplicate takes no capacity.
  pub async fn try_push_dedup(
    &self,
    name: impl Into<String>,
    payload: &(impl serde::Serialize + ?Sized),
    dedup_key: impl Into<String>,
  ) -> Result<JobId, EnqueueError> {
    let payload = |limit| serialize(payload, limit);
    let options = PushOptions::default().dedup_key(dedup_key);
    self.enqueue(name.into(), payload, options).await
  }

  /// Queues a job whose payload is JSON already.
  #[cfg(feature = "queue-cron")]
  pub(crate) async fn push_json(&self, name: &str, payload: Bytes) -> Result<JobId, EnqueueError> {
    self
      .enqueue(name.to_owned(), |_| Ok(payload), PushOptions::default())
      .await
  }

  /// Adds a job at once if it stays in memory. `payload` gets the most bytes that it may take.
  fn enqueue(
    &self,
    name: String,
    payload: impl FnOnce(Option<usize>) -> Result<Bytes, EnqueueError>,
    options: PushOptions,
  ) -> Enqueued<'_> {
    if self.inner.shutdown.load(Ordering::SeqCst) {
      return Either::Left(ready(Err(QueueError::Shutdown.into())));
    }
    #[cfg(feature = "signals")]
    let signal = (app_signals().hears(Event::JobQueued))
      .then(|| Signal::with_capacity(Event::JobQueued.id(), 2).meta("name", name.clone()));
    let announce = move |pushed: Pushed| {
      if let Pushed::New(_) = pushed {
        self.inner.notify.notify_one();
        #[cfg(feature = "signals")]
        if let Some(signal) = signal {
          let signal = signal.meta("id", pushed.id().to_string());
          crate::rt::spawn(SignalArbiter::emit_app(signal));
        }
      }
      pushed.id()
    };
    let Some(remote) = &self.inner.remote else {
      let pushed = self.enqueue_in_memory(name, payload, options);
      return Either::Left(ready(pushed.map(announce)));
    };
    let payload = payload(None);
    Either::Right(Box::pin(async move {
      let pushed = remote.backend.push(&name, payload?, options).await?;
      Ok(announce(pushed))
    }))
  }

  fn enqueue_in_memory(
    &self,
    name: String,
    payload: impl FnOnce(Option<usize>) -> Result<Bytes, EnqueueError>,
    options: PushOptions,
  ) -> Result<Pushed, EnqueueError> {
    let run_after = match options.delay {
      Some(delay) => Some(
        Instant::now()
          .checked_add(delay)
          .ok_or_else(|| QueueError::HandlerError("job delay exceeds the clock range".into()))?,
      ),
      None => None,
    };
    // Jobs of all names wait in one queue, and a key is that of its name's jobs.
    let dedup_key = (options.dedup_key).map(|key| Arc::<str>::from(format!("{name}\0{key}")));
    if let Some(key) = &dedup_key {
      let pending = self.inner.pending.lock();
      if self.inner.shutdown.load(Ordering::SeqCst) {
        return Err(QueueError::Shutdown.into());
      }
      if let Some(id) = pending.existing_id(key) {
        return Ok(Pushed::Duplicate(id));
      }
    }
    let payload = payload(self.inner.limits.payload_bytes)?;
    let mut pending = self.inner.pending.lock();
    if self.inner.shutdown.load(Ordering::SeqCst) {
      return Err(QueueError::Shutdown.into());
    }
    if let Some(id) = dedup_key.as_ref().and_then(|key| pending.existing_id(key)) {
      return Ok(Pushed::Duplicate(id));
    }
    let permit = (self.inner.budget).reserve(payload.len(), &self.inner.limits)?;
    let id = JobId::new(self.inner.next_id.fetch_add(1, Ordering::SeqCst).into());
    pending.push(PendingJob {
      _permit: Some(permit),
      id,
      name,
      payload,
      attempt: 0,
      lost: 0,
      run_after,
      dedup_key,
    });
    Ok(Pushed::New(id))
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
