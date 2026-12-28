use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures_util::future::join_all;
use futures_util::future::join4;
use http::HeaderMap;
use http::HeaderValue;
use tako_rs_core::queue::JobHeaders;
use tako_rs_core::queue::backend::BackendError;
use tako_rs_core::queue::backend::JobId;
use tako_rs_core::queue::backend::Lease;
use tako_rs_core::queue::backend::PushOptions;
use tako_rs_core::queue::backend::Pushed;
use tako_rs_core::queue::backend::QueueBackend;
use tako_rs_core::queue::backend::ReservedJob;

use super::AT_ONCE;
use super::LONG;
use super::SHORT;
use super::alike;
use super::ask;
use super::expiry;
use super::new_key;
use super::sleep;

/// Checks a [`QueueBackend`]: a job is with one worker at a time, until that worker settles it or
/// its lease runs out; it keeps its payload, headers and counts on the way; and a deduplication
/// key counts for as long as it should.
///
/// The order of the jobs, [`QueueBackend::ready`] and the limits of the store are not checked. It
/// must have room for a hundred small jobs. Panics at the first promise the store breaks, or if
/// an operation fails.
pub async fn queue_backend(store: &(impl QueueBackend + ?Sized)) {
  contents(store).await;
  settling(store).await;
  races(store).await;
  join4(leases(store), delays(store), keys(store), windows(store)).await;
}

/// What a store must keep as it is.
const PAYLOAD: &[u8] = b"{\"to\":\"\xC3\xA9\"}\0\xFF";

/// Any text can be an error; a store may cut it.
const ERROR: &str = "it broke: \u{e9}\n\0'";

/// How often to look for a job that is there: a store may need a moment to find it.
const LOOKS: usize = 50;
const BREAK: Duration = Duration::from_millis(100);

async fn find(
  store: &(impl QueueBackend + ?Sized),
  queues: &[String],
  lease: Duration,
) -> Option<ReservedJob> {
  for _ in 0..LOOKS {
    let job = ask("reserve", store.reserve(queues, lease)).await;
    if job.is_some() {
      return job;
    }
    sleep(BREAK).await;
  }
  None
}

/// One queue of the store, with a name nobody else uses.
struct Jobs<'a, S: ?Sized> {
  store: &'a S,
  queue: String,
}

impl<'a, S: QueueBackend + ?Sized> Jobs<'a, S> {
  fn new(store: &'a S) -> Self {
    let queue = new_key();
    Self { store, queue }
  }

  async fn pushed(&self, options: PushOptions) -> Pushed {
    let payload = Bytes::from_static(PAYLOAD);
    ask("push", self.store.push(&self.queue, payload, options)).await
  }

  async fn push(&self, options: PushOptions, why: &str) -> JobId {
    match self.pushed(options).await {
      Pushed::New(id) => id,
      Pushed::Duplicate(_) => panic!("`push` returned a duplicate for {why}"),
    }
  }

  async fn assert_duplicate(&self, options: PushOptions, id: JobId, why: &str) {
    match self.pushed(options).await {
      Pushed::Duplicate(found) => assert_eq!(found, id, "the duplicate of another job, {why}"),
      Pushed::New(_) => panic!("`push` stored a second job for a key {why}"),
    }
  }

  async fn take(&self, lease: Duration) -> Option<ReservedJob> {
    let queues = std::slice::from_ref(&self.queue);
    ask("reserve", self.store.reserve(queues, lease)).await
  }

  async fn taken(&self, lease: Duration, why: &str) -> ReservedJob {
    let job = find(self.store, std::slice::from_ref(&self.queue), lease).await;
    job.unwrap_or_else(|| panic!("`reserve` returned nothing, but {why}"))
  }

  async fn assert_empty(&self, why: &str) {
    let job = self.take(LONG).await;
    assert!(job.is_none(), "`reserve` returned a job {why}");
  }

  async fn complete(&self, job: &ReservedJob) {
    ask("complete", self.store.complete(&job.lease)).await;
  }

  /// Every operation on a lease that is over must say so, and leave the job alone.
  async fn assert_lost(&self, held: &Lease, why: &str) {
    let store = self.store;
    assert_refused("extend", store.extend(held, LONG).await, why);
    assert_refused("complete", store.complete(held).await, why);
    assert_refused("retry", store.retry(held, Duration::ZERO, ERROR).await, why);
    assert_refused("release", store.release(held).await, why);
    assert_refused("dead_letter", store.dead_letter(held, ERROR).await, why);
  }
}

fn assert_refused(operation: &str, answer: Result<(), BackendError>, why: &str) {
  match answer {
    Err(BackendError::LeaseLost) => {}
    Err(error) => panic!("`{operation}` failed {why}: {error}"),
    Ok(()) => panic!("`{operation}` worked {why}; it must return `LeaseLost`"),
  }
}

fn headers() -> JobHeaders {
  let mut headers = HeaderMap::new();
  headers.insert("traceparent", HeaderValue::from_static("00-1-2-01"));
  headers.append("x-tag", HeaderValue::from_static("first"));
  headers.append("x-tag", HeaderValue::from_static(""));
  headers.append("x-tag", HeaderValue::from_bytes(b"\xFF\x80").unwrap());
  headers.into()
}

fn assert_counts(job: &ReservedJob, attempt: u32, lost: u32, why: &str) {
  assert_eq!(job.attempt, attempt, "the `attempt` {why}");
  assert_eq!(job.lost, lost, "the `lost` leases {why}");
}

fn assert_contents(job: &ReservedJob, queue: &str, why: &str) {
  assert_eq!(job.queue, queue, "the queue changed {why}");
  assert_eq!(job.payload, PAYLOAD, "the payload changed {why}");
  assert_eq!(*job.headers, *headers(), "the headers changed {why}");
}

async fn contents(store: &(impl QueueBackend + ?Sized)) {
  let jobs = Jobs::new(store);
  jobs.assert_empty("of a queue that nobody used").await;
  let start = Instant::now();
  let options = || PushOptions::default().headers(headers());
  let id = jobs.push(options(), "a job without a key").await;
  let job = jobs.taken(LONG, "a job waits").await;
  assert_eq!(
    job.lease.id, id,
    "`reserve` returned another id than `push`"
  );
  assert_contents(&job, &jobs.queue, "between `push` and `reserve`");
  assert_counts(&job, 0, 0, "of a new job");
  let elapsed = start.elapsed() + Duration::from_secs(5);
  let waited = job.waited.is_none_or(|waited| waited <= elapsed);
  assert!(waited, "a new job `waited` for {:?}", job.waited);
  jobs.assert_empty("that is with a worker").await;
  ask("extend", store.extend(&job.lease, LONG)).await;
  jobs.assert_empty("whose lease was extended").await;
  jobs.complete(&job).await;
  jobs.assert_empty("that is done").await;
  jobs.assert_lost(&job.lease, "on a job that is done").await;
  let empty = store.push(&jobs.queue, Bytes::new(), PushOptions::default());
  let empty = ask("push", empty).await.id();
  assert_ne!(empty, id, "two jobs have one id");
  let job = jobs.taken(LONG, "a job without a payload waits").await;
  assert!(job.payload.is_empty(), "an empty payload changed");
  assert!(job.headers.is_empty(), "a job got headers");
  jobs.complete(&job).await;
  names(store).await;
}

/// Queues whose names are alike are not the same, and `reserve` looks into all it is given.
async fn names(store: &(impl QueueBackend + ?Sized)) {
  let names = alike(&new_key());
  for name in &names {
    let payload = Bytes::copy_from_slice(name.as_bytes());
    ask("push", store.push(name, payload, PushOptions::default())).await;
  }
  let (first, rest) = names.split_first().unwrap();
  let mut found = Vec::new();
  for _ in rest {
    let job = find(store, rest, LONG).await;
    let job = job.expect("`reserve` must find the jobs of every queue it is given");
    assert_ne!(
      job.queue, *first,
      "`reserve` returned a job of another queue"
    );
    let own = job.payload == job.queue.as_bytes();
    assert!(
      own,
      "`reserve` returned a job under the name of another queue"
    );
    ask("complete", store.complete(&job.lease)).await;
    found.push(job.queue);
  }
  found.sort_unstable();
  found.dedup();
  assert_eq!(found.len(), rest.len(), "`reserve` returned a job twice");
  let job = ask("reserve", store.reserve(rest, LONG)).await;
  assert!(job.is_none(), "`reserve` returned a job of another queue");
  let first = std::slice::from_ref(first);
  let job = find(store, first, LONG).await;
  let job = job.expect("a job was lost to a queue with a name like its own");
  ask("complete", store.complete(&job.lease)).await;
}

/// The ways in which a job goes back to its queue, and the one in which it does not.
async fn settling(store: &(impl QueueBackend + ?Sized)) {
  let jobs = Jobs::new(store);
  let id = jobs
    .push(PushOptions::default().headers(headers()), "a new job")
    .await;
  let first = jobs.taken(LONG, "a job waits").await;
  ask("release", store.release(&first.lease)).await;
  let second = jobs.taken(LONG, "a job was released").await;
  assert_eq!(second.lease.id, id, "`release` changed the id");
  assert_contents(&second, &jobs.queue, "at `release`");
  assert_counts(&second, 0, 0, "must stay at `release`");
  jobs
    .assert_lost(&first.lease, "on a job that another worker has")
    .await;
  ask("retry", store.retry(&second.lease, Duration::ZERO, ERROR)).await;
  jobs
    .assert_lost(&second.lease, "on a job that waits for a retry")
    .await;
  let third = jobs.taken(LONG, "a job is to be retried at once").await;
  assert_eq!(third.lease.id, id, "`retry` changed the id");
  assert_contents(&third, &jobs.queue, "at `retry`");
  assert_counts(&third, 1, 0, "after one `retry`");
  let generations = [&first, &second, &third].map(|job| job.lease.generation);
  let [a, b, c] = generations;
  assert!(a != b && b != c && a != c, "two leases have one generation");
  ask("dead_letter", store.dead_letter(&third.lease, ERROR)).await;
  jobs.assert_empty("that is a dead letter").await;
  jobs.assert_lost(&third.lease, "on a dead letter").await;
}

async fn races(store: &(impl QueueBackend + ?Sized)) {
  let jobs = Jobs::new(store);
  let mut waiting = Vec::with_capacity(AT_ONCE);
  for _ in 0..AT_ONCE {
    waiting.push(jobs.push(PushOptions::default(), "a new job").await);
  }
  let mut found = Vec::<ReservedJob>::new();
  for _ in 0..LOOKS {
    let takes = join_all((0..AT_ONCE * 2).map(|_| jobs.take(LONG))).await;
    found.extend(takes.into_iter().flatten());
    if found.len() >= AT_ONCE {
      break;
    }
    sleep(BREAK).await;
  }
  let mut ids = found.iter().map(|job| job.lease.id).collect::<Vec<_>>();
  ids.sort_unstable();
  waiting.sort_unstable();
  assert_eq!(
    ids, waiting,
    "workers that reserve at the same time must get each job once"
  );
  for job in &found {
    let held = &job.lease;
    let answers = join4(
      store.complete(held),
      store.retry(held, Duration::ZERO, ERROR),
      store.dead_letter(held, ERROR),
      store.release(held),
    );
    let mut settled = 0;
    for answer in <[_; 4]>::from(answers.await) {
      match answer {
        Ok(()) => settled += 1,
        Err(BackendError::LeaseLost) => {}
        Err(error) => panic!("a job could not be settled: {error}"),
      }
    }
    assert_eq!(settled, 1, "a lease must settle its job once");
  }
  while let Some(job) = jobs.take(LONG).await {
    jobs.complete(&job).await;
  }
  let jobs = Jobs::new(store);
  let key = new_key();
  let same = || jobs.pushed(PushOptions::default().dedup_key(&key));
  let pushed = join_all((0..AT_ONCE).map(|_| same())).await;
  let new = pushed.iter().filter(|p| matches!(p, Pushed::New(_)));
  assert_eq!(
    new.count(),
    1,
    "one key, pushed at the same time, is one job"
  );
  let one = pushed.iter().all(|p| p.id() == pushed[0].id());
  assert!(one, "duplicates of one job have different ids");
  let job = jobs.taken(LONG, "a job waits").await;
  jobs.complete(&job).await;
  jobs.assert_empty("that is a duplicate").await;
}

/// A lease that runs out gives the job back, and nothing of the worker counts any more.
async fn leases(store: &(impl QueueBackend + ?Sized)) {
  let [lost, extended, cut] = [Jobs::new(store), Jobs::new(store), Jobs::new(store)];
  for jobs in [&lost, &extended, &cut] {
    let options = PushOptions::default().headers(headers());
    jobs.push(options, "a new job").await;
  }
  let first = lost.taken(SHORT, "a job waits").await;
  let long = extended.taken(SHORT, "a job waits").await;
  ask("extend", store.extend(&long.lease, LONG)).await;
  let short = cut.taken(LONG, "a job waits").await;
  ask("extend", store.extend(&short.lease, SHORT)).await;
  expiry().await;
  let why = "on a lease that ran out, though nobody took the job since";
  lost.assert_lost(&first.lease, why).await;
  let again = lost.taken(LONG, "a lease ran out").await;
  assert_eq!(
    again.lease.id, first.lease.id,
    "a lost lease changed the id"
  );
  let fresh = again.lease.generation != first.lease.generation;
  assert!(fresh, "two leases have one generation");
  assert_contents(&again, &lost.queue, "when its lease ran out");
  assert_counts(&again, 0, 1, "after a lease ran out");
  lost
    .assert_lost(&first.lease, "on a job that another worker has")
    .await;
  ask("retry", store.retry(&again.lease, Duration::ZERO, ERROR)).await;
  let again = lost.taken(LONG, "a job is to be retried at once").await;
  assert_counts(&again, 1, 1, "after a lost lease and a `retry`");
  lost.complete(&again).await;
  extended.assert_empty("whose lease was extended").await;
  extended.complete(&long).await;
  let short = cut.taken(LONG, "`extend` had cut the lease").await;
  cut.complete(&short).await;
}

async fn delays(store: &(impl QueueBackend + ?Sized)) {
  let [pushed, retried] = [Jobs::new(store), Jobs::new(store)];
  retried.push(PushOptions::default(), "a new job").await;
  let job = retried.taken(LONG, "a job waits").await;
  ask("retry", store.retry(&job.lease, SHORT, ERROR)).await;
  retried
    .assert_empty("before the delay of its `retry`")
    .await;
  pushed
    .push(PushOptions::default().delay(SHORT), "a new job")
    .await;
  pushed.assert_empty("before its delay").await;
  expiry().await;
  for jobs in [&pushed, &retried] {
    let job = jobs.taken(LONG, "the delay is over").await;
    assert_eq!(job.lost, 0, "a delay is not a lost lease");
    jobs.complete(&job).await;
  }
}

/// A key without a time counts while its job waits.
async fn keys(store: &(impl QueueBackend + ?Sized)) {
  let jobs = Jobs::new(store);
  let names = alike(&new_key());
  let key = |name: &str| PushOptions::default().dedup_key(name);
  let id = jobs.push(key(&names[0]).delay(SHORT), "a new key").await;
  let why = "whose job waits for its delay";
  jobs.assert_duplicate(key(&names[0]), id, why).await;
  let other = Jobs::new(store);
  other.push(key(&names[0]), "the key of another queue").await;
  let job = other.taken(LONG, "a job waits").await;
  let next = other
    .push(key(&names[0]), "a key whose job runs already")
    .await;
  other.complete(&job).await;
  let why = "whose second job waits, though the first is done";
  other.assert_duplicate(key(&names[0]), next, why).await;
  let job = other.taken(LONG, "a job waits").await;
  ask("retry", store.retry(&job.lease, SHORT, ERROR)).await;
  let why = "whose job waits for a retry";
  other.assert_duplicate(key(&names[0]), next, why).await;
  let similar = Jobs::new(store);
  for name in &names {
    similar.push(key(name), "a key like another one").await;
  }
  for _ in &names {
    let job = similar.taken(LONG, "a job waits").await;
    similar.complete(&job).await;
  }
  expiry().await;
  for jobs in [&jobs, &other] {
    let job = jobs.taken(LONG, "the delay is over").await;
    jobs.complete(&job).await;
    jobs.push(key(&names[0]), "a key whose job is done").await;
    let job = jobs.taken(LONG, "a job waits").await;
    jobs.complete(&job).await;
  }
}

/// A key with a time counts for that long, whatever becomes of its job.
async fn windows(store: &(impl QueueBackend + ?Sized)) {
  let jobs = Jobs::new(store);
  let (done, dead, over) = (new_key(), new_key(), new_key());
  let key = |name: &str, time| PushOptions::default().dedup_key(name).dedup_for(time);
  let id = jobs.push(key(&done, LONG), "a new key").await;
  let job = jobs.taken(LONG, "a job waits").await;
  let why = "with a time, whose job runs";
  jobs.assert_duplicate(key(&done, LONG), id, why).await;
  jobs.complete(&job).await;
  let why = "with a time, whose job is done";
  jobs.assert_duplicate(key(&done, LONG), id, why).await;
  let id = jobs.push(key(&dead, LONG), "a new key").await;
  let job = jobs.taken(LONG, "a job waits").await;
  ask("dead_letter", store.dead_letter(&job.lease, ERROR)).await;
  let why = "with a time, whose job is a dead letter";
  jobs.assert_duplicate(key(&dead, LONG), id, why).await;
  jobs.push(key(&over, SHORT), "a new key").await;
  let job = jobs.taken(LONG, "a job waits").await;
  jobs.complete(&job).await;
  expiry().await;
  jobs
    .push(key(&over, SHORT), "a key whose time is over")
    .await;
  let job = jobs.taken(LONG, "a job waits").await;
  jobs.complete(&job).await;
  jobs.assert_empty("that is a duplicate").await;
}
