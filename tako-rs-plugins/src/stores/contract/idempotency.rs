use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures_util::future::join;
use futures_util::future::join_all;

use super::AT_ONCE;
use super::LONG;
use super::SHORT;
use super::alike;
use super::ask;
use super::expiry;
use super::new_key;
use super::sleep;
use crate::stores::IdempotencyBegin;
use crate::stores::IdempotencyEntry;
use crate::stores::IdempotencyStore;

/// Checks an [`IdempotencyStore`]: a key has one owner at a time, only its lease can complete or
/// free it, and a completed response comes back as it was until it expires.
///
/// The leases of the store must last longer than the test. Panics at the first promise the store
/// breaks, or if an operation fails.
pub async fn idempotency_store(store: &(impl IdempotencyStore + ?Sized)) {
  leases(store).await;
  waiting(store).await;
  races(store).await;
  lifetimes(store).await;
}

const SIGNATURE: [u8; 32] = [0xA7; 32];

/// How soon a waiting request must hear of a change.
const SOON: Duration = Duration::from_secs(5);

fn answer(body: &'static [u8]) -> IdempotencyEntry {
  let header = |name: &str, value: &[u8]| (name.to_owned(), value.to_vec());
  IdempotencyEntry {
    status: 201,
    headers: vec![
      header("set-cookie", b"a=1"),
      header("x-bytes", b"\xFF\x80"),
      header("set-cookie", b"b=2"),
    ],
    body: Bytes::from_static(body),
    payload_sig: SIGNATURE,
    completed: true,
  }
}

async fn acquired(store: &(impl IdempotencyStore + ?Sized), key: &str, why: &str) -> String {
  match ask("begin", store.begin(key, SIGNATURE)).await {
    IdempotencyBegin::Acquired(lease) => lease,
    IdempotencyBegin::Existing(_) => panic!("`begin` must give a lease for a key {why}"),
  }
}

async fn existing(store: &(impl IdempotencyStore + ?Sized), key: &str) -> IdempotencyEntry {
  match ask("begin", store.begin(key, [1; 32])).await {
    IdempotencyBegin::Existing(entry) => entry,
    IdempotencyBegin::Acquired(_) => panic!("`begin` gave a second lease for a key"),
  }
}

fn assert_pending(entry: &IdempotencyEntry) {
  assert!(!entry.completed, "a key without a response is completed");
  let signed = entry.payload_sig == SIGNATURE;
  assert!(signed, "`payload_sig` must be that of the lease's owner");
}

fn assert_answer(entry: &IdempotencyEntry, expected: &IdempotencyEntry) {
  assert!(entry.completed, "a completed key is pending");
  assert_eq!(entry.status, expected.status, "the status changed");
  assert_eq!(
    entry.headers, expected.headers,
    "the headers or their order changed"
  );
  assert_eq!(entry.body, expected.body, "the body changed");
  let signed = entry.payload_sig == expected.payload_sig;
  assert!(signed, "`payload_sig` changed");
}

async fn leases(store: &(impl IdempotencyStore + ?Sized)) {
  let key = new_key();
  let entry = ask("get", store.get(&key)).await;
  assert!(entry.is_none(), "`get` returned an entry that nobody began");
  let first = acquired(store, &key, "that nobody uses").await;
  assert_pending(&existing(store, &key).await);
  let entry = ask("get", store.get(&key)).await;
  assert_pending(&entry.expect("`get` must return a pending entry"));

  let wrong = new_key();
  let done = ask(
    "complete",
    store.complete(&key, &wrong, answer(b"wrong"), LONG),
  )
  .await;
  assert!(!done, "`complete` applied without the lease");
  let done = ask("remove", store.remove(&key, &wrong)).await;
  assert!(!done, "`remove` applied without the lease");
  assert_pending(&existing(store, &key).await);

  let done = ask("remove", store.remove(&key, &first)).await;
  assert!(done, "`remove` must apply with the lease");
  let second = acquired(store, &key, "that was freed").await;
  assert_ne!(first, second, "two owners got the same lease");
  let done = ask(
    "complete",
    store.complete(&key, &first, answer(b"old"), LONG),
  )
  .await;
  assert!(
    !done,
    "`complete` applied with the lease of an earlier owner"
  );
  let done = ask("remove", store.remove(&key, &first)).await;
  assert!(!done, "`remove` applied with the lease of an earlier owner");

  let kept = answer(b"\x00\xFFbody");
  let done = ask(
    "complete",
    store.complete(&key, &second, kept.clone(), LONG),
  )
  .await;
  assert!(done, "`complete` must apply with the lease");
  ask("sweep", store.sweep()).await;
  assert_answer(&existing(store, &key).await, &kept);
  let entry = ask("get", store.get(&key)).await;
  assert_answer(&entry.expect("`get` must return a completed entry"), &kept);

  for key in alike(&key) {
    acquired(store, &key, "that only looks like another").await;
  }
}

async fn waiting(store: &(impl IdempotencyStore + ?Sized)) {
  let entry = ask("wait", store.wait(&new_key(), None)).await;
  assert!(
    entry.is_none(),
    "`wait` returned an entry that nobody began"
  );
  let [completed, freed] = [new_key(), new_key()];
  let lease = acquired(store, &completed, "that nobody uses").await;
  let limit = Some(Duration::from_millis(100));
  let entry = ask("wait", store.wait(&completed, limit)).await;
  assert_pending(&entry.expect("`wait` must return the pending entry at its timeout"));

  let started = Instant::now();
  let later = async {
    sleep(Duration::from_millis(100)).await;
    ask(
      "complete",
      store.complete(&completed, &lease, answer(b"done"), LONG),
    )
    .await
  };
  let (entry, _) = join(ask("wait", store.wait(&completed, Some(SOON * 2))), later).await;
  let entry = entry.expect("`wait` must return the completed entry");
  assert_answer(&entry, &answer(b"done"));
  let entry = ask("wait", store.wait(&completed, Some(SOON * 2))).await;
  let entry = entry.expect("`wait` must return an entry that is complete already");
  assert_answer(&entry, &answer(b"done"));

  let lease = acquired(store, &freed, "that nobody uses").await;
  let later = async {
    sleep(Duration::from_millis(100)).await;
    ask("remove", store.remove(&freed, &lease)).await
  };
  let (entry, _) = join(ask("wait", store.wait(&freed, Some(SOON * 2))), later).await;
  assert!(entry.is_none(), "`wait` returned an entry that was removed");
  let soon = started.elapsed() < SOON;
  assert!(soon, "`wait` must return soon after the key changes");
}

async fn races(store: &(impl IdempotencyStore + ?Sized)) {
  let key = new_key();
  let begins = (0..AT_ONCE).map(|_| ask("begin", store.begin(&key, SIGNATURE)));
  let answers = join_all(begins).await;
  let owners = (answers.iter()).filter(|begin| matches!(begin, IdempotencyBegin::Acquired(_)));
  assert_eq!(
    owners.count(),
    1,
    "of requests at the same time, one must get the lease"
  );

  for _ in 0..AT_ONCE {
    let key = new_key();
    let lease = acquired(store, &key, "that nobody uses").await;
    let complete = ask("complete", store.complete(&key, &lease, answer(b"1"), LONG));
    let begin = ask("begin", store.begin(&key, SIGNATURE));
    let (completed, begin) = join(complete, begin).await;
    assert!(completed, "`complete` must apply with the lease");
    let waited = matches!(begin, IdempotencyBegin::Existing(_));
    assert!(
      waited,
      "`begin` gave a second lease while a response was stored"
    );
    assert_answer(&existing(store, &key).await, &answer(b"1"));
  }
}

async fn lifetimes(store: &(impl IdempotencyStore + ?Sized)) {
  let [short, long] = [new_key(), new_key()];
  let mut old = String::new();
  for (key, ttl) in [(&long, LONG), (&short, SHORT)] {
    old = acquired(store, key, "that nobody uses").await;
    let done = ask("complete", store.complete(key, &old, answer(b"kept"), ttl)).await;
    assert!(done, "`complete` must apply with the lease");
  }
  expiry().await;
  let entry = ask("get", store.get(&short)).await;
  assert!(entry.is_none(), "`get` returned an entry that has expired");
  acquired(store, &short, "whose response has expired").await;
  let done = ask(
    "complete",
    store.complete(&short, &old, answer(b"old"), LONG),
  )
  .await;
  assert!(
    !done,
    "`complete` applied with the lease of an earlier owner"
  );
  ask("sweep", store.sweep()).await;
  assert_pending(&existing(store, &short).await);
  assert_answer(&existing(store, &long).await, &answer(b"kept"));
}
