//! The keys of a token issuer, from the JWK set it publishes.

mod document;

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use futures_util::future::Shared;
use parking_lot::Mutex;
use parking_lot::RwLock;
use tako_rs_core::rt;
use tako_rs_core::types::BoxError;
use tokio::sync::oneshot;

use super::JwksProvider;
use super::StoreResult;
use super::VerificationKey;

/// The wait after a failed fetch while there is no set to fall back on.
const RETRY: Duration = Duration::from_secs(3);

type Outcome = Result<(), Arc<dyn Error + Send + Sync>>;
type KeysByKid = HashMap<String, Vec<VerificationKey>>;
type Fetch = dyn Fn() -> BoxFuture<'static, StoreResult<KeysByKid>> + Send + Sync;

/// Fetches the JWK set of an issuer when it is needed, and keeps it. Clones share the set.
///
/// A set is fetched again once it is old, while requests go on with the old one, and for a `kid`
/// that is not in it. However many requests ask, one fetch runs at a time.
#[derive(Clone)]
pub struct JwksCache {
  shared: Arc<State>,
  refresh_after: Duration,
  stale_for: Duration,
  cooldown: Duration,
  timeout: Duration,
}

struct State {
  fetch: Box<Fetch>,
  set: RwLock<Option<KeySet>>,
  last: Mutex<Option<Attempt>>,
}

struct KeySet {
  keys: KeysByKid,
  asked_at: Instant,
}

/// A fetch that runs, or the last one that ended.
#[derive(Clone)]
struct Attempt {
  started: Instant,
  /// The one before it failed.
  after_error: bool,
  outcome: Shared<oneshot::Receiver<Outcome>>,
}

impl JwksCache {
  /// `fetch` returns the JSON document, typically from the `jwks_uri` of the issuer, with any
  /// HTTP client. Check the status there: an error page is not a key set.
  pub fn new<F, Fut, D>(fetch: F) -> Self
  where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = StoreResult<D>> + Send + 'static,
    D: AsRef<[u8]> + Send + 'static,
  {
    let fetch = move || {
      let document = fetch();
      async move { document::parse(document.await?.as_ref()) }.boxed()
    };
    Self {
      shared: Arc::new(State {
        fetch: Box::new(fetch),
        set: RwLock::new(None),
        last: Mutex::new(None),
      }),
      refresh_after: Duration::from_mins(10),
      stale_for: Duration::from_hours(24),
      cooldown: Duration::from_secs(30),
      timeout: Duration::from_secs(10),
    }
  }

  /// The age at which a set is fetched again, 10 minutes by default. Requests do not wait for it
  /// up to twice this age, so a key that the issuer withdraws can be accepted that long.
  #[must_use]
  pub fn refresh_after(mut self, age: Duration) -> Self {
    self.refresh_after = age;
    self
  }

  /// How much longer a set is used while the issuer cannot be reached, 24 hours by default.
  #[must_use]
  pub fn stale_for(mut self, time: Duration) -> Self {
    self.stale_for = time;
    self
  }

  /// The time between two fetches for a `kid` that is not in the set, or after an error, 30
  /// seconds by default. Tokens with invented ids cannot cause more.
  #[must_use]
  pub fn cooldown(mut self, time: Duration) -> Self {
    self.cooldown = time;
    self
  }

  /// The longest a fetch may take, 10 seconds by default.
  #[must_use]
  pub fn timeout(mut self, time: Duration) -> Self {
    self.timeout = time;
    self
  }

  /// Fetches the set now, for a server that should not start without it, or when the issuer
  /// says that it has new keys.
  pub async fn refresh(&self) -> StoreResult<()> {
    self.attempt(|_, _| false).end().await
  }

  /// Joins the fetch that runs, or starts one unless the `last` one will do.
  fn attempt(&self, will_do: impl FnOnce(Duration, &Outcome) -> bool) -> Attempt {
    let mut last = self.shared.last.lock();
    let mut after_error = false;
    if let Some(attempt) = &*last {
      let Some(outcome) = attempt.outcome.clone().now_or_never().map(flat) else {
        return attempt.clone();
      };
      if will_do(attempt.started.elapsed(), &outcome) {
        return attempt.clone();
      }
      after_error = outcome.is_err();
    }
    let (sender, receiver) = oneshot::channel();
    let started = Instant::now();
    let attempt = Attempt {
      started,
      after_error,
      outcome: receiver.shared(),
    };
    *last = Some(attempt.clone());
    let (state, timeout) = (Arc::clone(&self.shared), self.timeout);
    // A task of its own, so that a request that leaves does not take the others' fetch along.
    rt::spawn(async move {
      let outcome = state.load(started, timeout).await;
      if let Err(error) = &outcome {
        tracing::warn!(%error, "could not fetch the JWK set");
      }
      let _ = sender.send(outcome);
    });
    attempt
  }

  /// The keys of `kid` in the set, and the age of the set.
  fn look_up(&self, kid: &str) -> Option<(Option<Vec<VerificationKey>>, Duration)> {
    let set = self.shared.set.read();
    let set = set.as_ref()?;
    Some((set.keys.get(kid).cloned(), set.asked_at.elapsed()))
  }
}

impl Attempt {
  async fn end(self) -> StoreResult<()> {
    flat(self.outcome.await).map_err(|error| Box::new(error).into())
  }
}

/// A fetch that panicked, or whose worker stopped, never sent its outcome.
fn flat(outcome: Result<Outcome, oneshot::error::RecvError>) -> Outcome {
  outcome.unwrap_or_else(|_| Err(failure("the fetch of the JWK set was aborted")))
}

fn failure(message: &str) -> Arc<dyn Error + Send + Sync> {
  Arc::from(BoxError::from(message))
}

impl State {
  async fn load(&self, asked_at: Instant, timeout: Duration) -> Outcome {
    let keys = match rt::timeout(timeout, (self.fetch)()).await {
      Ok(keys) => keys.map_err(Arc::from)?,
      Err(_) => return Err(failure("the fetch of the JWK set timed out")),
    };
    *self.set.write() = Some(KeySet { keys, asked_at });
    Ok(())
  }
}

#[async_trait]
impl JwksProvider for JwksCache {
  async fn keys_for(&self, kid: &str) -> StoreResult<Vec<VerificationKey>> {
    let lifetime = self.refresh_after.saturating_add(self.stale_for);
    let known = self.look_up(kid).filter(|(_, age)| *age < lifetime);
    let has_set = known.is_some();
    if let Some((Some(keys), set_age)) = known {
      if set_age < self.refresh_after {
        return Ok(keys);
      }
      let attempt = self.attempt(|age, last| last.is_err() && age < self.cooldown);
      // After a quiet time, the key may have been withdrawn long ago.
      let quiet = set_age >= self.refresh_after.saturating_mul(2) && !attempt.after_error;
      if !quiet || attempt.end().await.is_err() {
        return Ok(keys);
      }
    } else {
      let gap = if has_set {
        self.cooldown
      } else {
        self.cooldown.min(RETRY)
      };
      let attempt = self.attempt(|age, last| (has_set || last.is_err()) && age < gap);
      attempt.end().await?;
    }
    // Whatever its age: a slow issuer's set may be old when it arrives.
    Ok(
      self
        .look_up(kid)
        .and_then(|(keys, _)| keys)
        .unwrap_or_default(),
    )
  }
}
