//! What the middleware and the queue need of a store, as checks for the tests of a store of your
//! own.
//!
//! Each function takes one store through its operations, some of them at the same time, and
//! panics at the first answer that would let two requests share a session, a lease or a quota, or
//! two workers a job.
//! They use new random keys, so the store may hold other data, and wait about two seconds for
//! entries to expire.
//!
//! The operations at the same time start in one task. Against a shared backend they meet there;
//! a store in this process also needs a test with threads.
//!
//! # Examples
//!
//! ```rust
//! use tako::stores::contract;
//! use tako::stores::memory::MemorySessionStore;
//!
//! # tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
//! contract::session_store(&MemorySessionStore::new()).await;
//! # });
//! ```

use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

use futures_util::future::join_all;

use super::StoreResult;
use super::runtime::sleep;

mod csrf;
mod idempotency;
mod queue;
mod rate_limit;
mod session;

pub use csrf::csrf_token_store;
pub use idempotency::idempotency_store;
pub use queue::queue_backend;
pub use rate_limit::rate_limit_store;
pub use session::session_store;

/// Longer than any check takes.
const LONG: Duration = Duration::from_secs(3600);
/// A lifetime that stores counting in whole seconds can keep too.
const SHORT: Duration = Duration::from_secs(1);
/// How many operations start at the same time.
const AT_ONCE: usize = 16;

fn new_key() -> String {
  uuid::Uuid::new_v4().simple().to_string()
}

/// Keys that a store must not take for each other, as some database collations do.
fn alike(key: &str) -> [String; 4] {
  [
    format!("{key}:Tenant"),
    format!("{key}:tenant"),
    format!("{key}:tenant "),
    format!("{key}:tenant:"),
  ]
}

/// What the operation returned; a store that fails cannot be checked.
async fn ask<T, E: Display>(operation: &str, answer: impl Future<Output = Result<T, E>>) -> T {
  match answer.await {
    Ok(value) => value,
    Err(error) => panic!("`{operation}` failed: {error}"),
  }
}

/// Which of the operations, started at the same time, returned true.
async fn applied<F>(operation: &str, attempts: impl IntoIterator<Item = F>) -> Vec<usize>
where
  F: Future<Output = StoreResult<bool>>,
{
  let answers = join_all(attempts.into_iter().map(|attempt| ask(operation, attempt))).await;
  let wins = answers.into_iter().enumerate().filter(|(_, won)| *won);
  wins.map(|(index, _)| index).collect()
}

/// Until everything stored for [`SHORT`] has expired.
async fn expiry() {
  sleep(SHORT * 2 + Duration::from_millis(100)).await;
}
