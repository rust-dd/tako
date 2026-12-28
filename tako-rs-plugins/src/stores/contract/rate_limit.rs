use futures_util::future::join_all;

use super::alike;
use super::ask;
use super::new_key;
use crate::stores::RateLimitStore;

/// Checks a [`RateLimitStore`] that allows each key `capacity` requests, between 4 and 1,000, and
/// frees less than one more during the test: requests at the same time never get more than that,
/// and a refused one costs nothing.
///
/// Panics at the first promise the store breaks, or if an operation fails.
pub async fn rate_limit_store(store: &(impl RateLimitStore + ?Sized), capacity: u32) {
  assert!(
    (4..=1000).contains(&capacity),
    "test with 4 to 1,000 requests"
  );
  let take = async |key: &str, cost| ask("consume", store.consume(key, cost)).await;
  let key = new_key();
  let Ok(first) = take(&key, 1).await else {
    panic!("the first request of a key was refused");
  };
  assert_eq!(first.limit, capacity, "`limit` must be the whole quota");
  assert_eq!(
    first.remaining,
    capacity - 1,
    "`remaining` after one request"
  );
  let Err(refused) = take(&key, capacity).await else {
    panic!("a request took more than was left");
  };
  assert!(
    refused.retry_after_secs > 0,
    "a refusal must say when to try again"
  );
  assert_eq!(
    refused.remaining,
    capacity - 1,
    "a refused request used quota"
  );
  let Ok(rest) = take(&key, capacity - 1).await else {
    panic!("a request for all that was left was refused");
  };
  assert_eq!(rest.remaining, 0, "`remaining` when all is used");
  assert!(
    take(&key, 1).await.is_err(),
    "a request was allowed with nothing left"
  );

  for other in alike(&key) {
    let whole = take(&other, capacity).await;
    assert!(whole.is_ok(), "two keys share one quota");
  }
  ask("sweep", store.sweep()).await;
  assert!(
    take(&key, 1).await.is_err(),
    "`sweep` gave back a quota that was used"
  );

  let key = new_key();
  let requests = (0..capacity * 2).map(|_| take(&key, 1));
  let allowed = join_all(requests).await.into_iter().flatten();
  assert_eq!(
    allowed.count(),
    capacity as usize,
    "requests at the same time must get the whole quota and no more"
  );
}
