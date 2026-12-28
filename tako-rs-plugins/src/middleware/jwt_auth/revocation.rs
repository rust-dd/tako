use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use scc::HashIndex;
use scc::hash_index::Entry;
use tako_rs_core::types::BuildHasher;

use crate::stores::StoreResult;

/// Synchronous because it runs on every request; back a remote list with a cache, or ask it in
/// [`JwtAuth::introspect`](super::JwtAuth::introspect).
pub trait RevocationList: Send + Sync + 'static {
  /// An error, for example from a cache that is too old to trust, answers `503`.
  fn is_revoked(&self, jti: &str) -> StoreResult<bool>;
}

/// How long an id outlives its token, since a verifier may allow for clocks that differ.
const MARGIN: Duration = Duration::from_secs(3600);

/// The fewest ids added between two sweeps.
const SWEEP: usize = 1024;

#[derive(Default)]
struct Revoked {
  /// The ids, each until when it is kept; `None` is for good.
  ids: HashIndex<String, Option<SystemTime>, BuildHasher>,
  /// Ids added since the last sweep, and how many that left.
  added: AtomicUsize,
  left: AtomicUsize,
}

/// In-memory revocation list keyed by `jti` (JWT ID claim).
///
/// # Examples
///
/// ```rust
/// use std::time::{Duration, SystemTime};
/// use tako::middleware::jwt_auth::InMemoryRevocationList;
///
/// let revoked = InMemoryRevocationList::new();
/// // `exp` is the claim of the token that the user logs out with.
/// let exp = 1_900_000_000;
/// revoked.revoke_until("4f1g23a12aa", SystemTime::UNIX_EPOCH + Duration::from_secs(exp));
/// ```
#[derive(Default, Clone)]
pub struct InMemoryRevocationList {
  inner: Arc<Revoked>,
}

impl InMemoryRevocationList {
  pub fn new() -> Self {
    Self::default()
  }

  /// Revokes a token for good: its id takes memory until [`unrevoke`](Self::unrevoke). For a
  /// token that expires, use [`revoke_until`](Self::revoke_until).
  pub fn revoke(&self, jti: impl Into<String>) {
    self.keep(jti.into(), None);
  }

  /// Revokes a token that expires at `expires`. Its id is dropped once the token has been
  /// expired for an hour.
  pub fn revoke_until(&self, jti: impl Into<String>, expires: SystemTime) {
    self.keep(jti.into(), expires.checked_add(MARGIN));
  }

  pub fn unrevoke(&self, jti: &str) {
    self.inner.ids.remove_sync(jti);
  }

  fn keep(&self, jti: String, until: Option<SystemTime>) {
    let Revoked { ids, added, left } = &*self.inner;
    match ids.entry_sync(jti) {
      Entry::Vacant(slot) => drop(slot.insert_entry(until)),
      Entry::Occupied(mut slot) => {
        let longest = slot.get().and_then(|old| until.map(|until| old.max(until)));
        slot.update(longest);
      }
    }
    if added.fetch_add(1, Ordering::Relaxed) >= SWEEP.max(left.load(Ordering::Relaxed)) {
      added.store(0, Ordering::Relaxed);
      let now = SystemTime::now();
      let mut kept = 0;
      ids.retain_sync(|_, until| {
        let keep = until.is_none_or(|until| until > now);
        kept += usize::from(keep);
        keep
      });
      left.store(kept, Ordering::Relaxed);
    }
  }
}

impl RevocationList for InMemoryRevocationList {
  fn is_revoked(&self, jti: &str) -> StoreResult<bool> {
    Ok(self.inner.ids.contains(jti))
  }
}

type Answer = Pin<Box<dyn Future<Output = StoreResult<bool>> + Send>>;

/// Whether the issuer still accepts a token.
pub(super) type Introspection = Arc<dyn Fn(&str) -> Answer + Send + Sync>;

type Key<C> = dyn Fn(&C) -> Option<String> + Send + Sync;

/// A list, and the claim that is its key.
pub(super) struct RevocationCheck<C> {
  pub(super) list: Box<dyn RevocationList>,
  pub(super) key: Box<Key<C>>,
}
