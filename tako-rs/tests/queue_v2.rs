#![cfg(not(feature = "compio"))]

use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tako::queue::Queue;
use tako_rs_core::queue::backend::MemoryBackend;
use tako_rs_core::queue::backend::PushOptions;
use tako_rs_core::queue::backend::QueueBackend;
use tako_rs_core::queue::backend::ReservedJob;

#[tokio::test]
async fn dedup_key_collapses_in_pending() {
  let counter = Arc::new(AtomicU32::new(0));
  let c = counter.clone();

  let queue = Queue::new();
  queue.register("noop", move |_job| {
    let c = c.clone();
    async move {
      c.fetch_add(1, Ordering::SeqCst);
      Ok(())
    }
  });

  // Pushed before the workers start, so all three are pending when dedup runs.
  let id_a = queue
    .push_with("noop", &(), PushOptions::default().dedup_key("key-1"))
    .await
    .unwrap();
  let id_b = queue
    .push_with("noop", &(), PushOptions::default().dedup_key("key-1"))
    .await
    .unwrap();
  let id_c = queue
    .push_with("noop", &(), PushOptions::default().dedup_key("key-1"))
    .await
    .unwrap();
  assert_eq!(id_a, id_b);
  assert_eq!(id_a, id_c);

  queue.start();
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert_eq!(counter.load(Ordering::SeqCst), 1);

  queue.shutdown(Duration::from_secs(1)).await;
}

async fn reserve(backend: &MemoryBackend) -> Option<ReservedJob> {
  let queues = ["emails".to_owned()];
  let lease = Duration::from_secs(60);
  backend.reserve(&queues, lease).await.unwrap()
}

#[tokio::test]
async fn memory_backend_push_and_reserve_round_trip() {
  let backend = MemoryBackend::new();
  let pushed = backend
    .push("emails", "hello".into(), PushOptions::default())
    .await
    .unwrap();

  let job = reserve(&backend).await.unwrap();
  assert_eq!(job.lease.id, pushed.id());
  assert_eq!(job.payload.as_ref(), b"hello");
  backend.complete(&job.lease).await.unwrap();
  assert!(reserve(&backend).await.is_none());
}

#[tokio::test]
async fn memory_backend_dead_letter_path() {
  let backend = MemoryBackend::new();
  let pushed = backend
    .push("emails", "x".into(), PushOptions::default())
    .await
    .unwrap();
  let job = reserve(&backend).await.unwrap();
  backend.dead_letter(&job.lease, "failed").await.unwrap();
  let dlq = backend.dead_letters();
  assert_eq!(dlq.len(), 1);
  assert_eq!(dlq[0].id, pushed.id());
}
