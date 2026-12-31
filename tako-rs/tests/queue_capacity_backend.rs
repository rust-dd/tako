use std::time::Duration;

use tako::Bytes;
use tako::queue::CapacityExceeded;
use tako::queue::QueueLimits;
use tako::queue::backend::BackendError;
use tako::queue::backend::MemoryBackend;
use tako::queue::backend::PushOptions;
use tako::queue::backend::Pushed;
use tako::queue::backend::QueueBackend;
use tako::queue::backend::ReservedJob;

const LEASE: Duration = Duration::from_secs(60);

async fn push(backend: &MemoryBackend, payload: &'static str) -> Result<Pushed, BackendError> {
  backend
    .push("q", Bytes::from(payload), PushOptions::default())
    .await
}

async fn reserve(backend: &MemoryBackend) -> ReservedJob {
  let queues = ["q".to_owned()];
  backend.reserve(&queues, LEASE).await.unwrap().unwrap()
}

#[cfg_attr(feature = "compio", compio::test)]
#[cfg_attr(not(feature = "compio"), tokio::test)]
async fn duplicate_push_succeeds_at_capacity() {
  let backend = MemoryBackend::new().with_limits(QueueLimits::new().max_jobs(1));
  let options = PushOptions::default().dedup_key("same");
  let first = backend
    .push("q", "first".into(), options.clone())
    .await
    .unwrap();
  let second = backend
    .push("q", "duplicate".into(), options)
    .await
    .unwrap();
  assert_eq!(second, Pushed::Duplicate(first.id()));
  assert_eq!(backend.pending_count(), 1);
}

#[cfg_attr(feature = "compio", compio::test)]
#[cfg_attr(not(feature = "compio"), tokio::test)]
async fn reserved_and_retrying_jobs_share_the_backend_budget() {
  let backend =
    MemoryBackend::new().with_limits(QueueLimits::new().max_jobs(1).max_payload_bytes(5));
  let first = push(&backend, "first").await.unwrap().id();
  let job = reserve(&backend).await;
  assert!(matches!(
    push(&backend, "next").await,
    Err(BackendError::Capacity(CapacityExceeded::Jobs { limit: 1 }))
  ));
  backend
    .retry(&job.lease, Duration::ZERO, "failed")
    .await
    .unwrap();
  assert_eq!(backend.outstanding_count(), 1);
  assert_eq!(backend.outstanding_payload_bytes(), 5);
  let retry = reserve(&backend).await;
  assert_eq!(retry.lease.id, first);
  assert_eq!(retry.payload.as_ref(), b"first");
  assert_eq!(retry.attempt, 1);
  backend.complete(&retry.lease).await.unwrap();
  assert_eq!(backend.outstanding_count(), 0);
  assert_eq!(backend.outstanding_payload_bytes(), 0);
  push(&backend, "next").await.unwrap();
}

#[cfg_attr(feature = "compio", compio::test)]
#[cfg_attr(not(feature = "compio"), tokio::test)]
async fn backend_dead_letters_release_active_budget_and_evict_oldest() {
  let backend = MemoryBackend::new().with_limits(
    QueueLimits::new()
      .max_jobs(1)
      .max_dead_letters(2)
      .max_dead_letter_bytes(3),
  );
  for payload in ["a", "bb", "c"] {
    push(&backend, payload).await.unwrap();
    let job = reserve(&backend).await;
    backend.dead_letter(&job.lease, "failed").await.unwrap();
    assert_eq!(backend.outstanding_count(), 0);
  }
  let dead = backend.dead_letters();
  assert_eq!(dead.len(), 2);
  assert_eq!(dead[0].payload.as_ref(), b"bb");
  assert_eq!(dead[1].payload.as_ref(), b"c");
  assert_eq!(backend.dead_letter_payload_bytes(), 3);
  assert_eq!(backend.dead_letter_evictions(), 1);
}
