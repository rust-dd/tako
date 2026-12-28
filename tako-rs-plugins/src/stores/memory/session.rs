use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use parking_lot::RwLock;
use scc::HashMap as SccHashMap;
use scc::hash_map::Entry;
use tako_rs_core::rt::later;
use tako_rs_core::types::BuildHasher;

use crate::stores::SessionStore;
use crate::stores::StoreResult;
use crate::stores::StoredSession;

struct SessionEntry {
  session: StoredSession,
  expires_at: Instant,
}

impl SessionEntry {
  fn is_live_at(&self, version: &str) -> bool {
    self.session.version == version && self.expires_at > Instant::now()
  }
}

#[derive(Default)]
struct Inner {
  entries: SccHashMap<String, SessionEntry, BuildHasher>,
  /// Read by rotations and written by revocations, which must not miss a session on its way to
  /// a new id. Every other operation touches one entry.
  moves: RwLock<()>,
  versions: AtomicU64,
}

/// In-memory session backend.
#[derive(Default, Clone)]
pub struct MemorySessionStore {
  inner: Arc<Inner>,
}

impl MemorySessionStore {
  pub fn new() -> Self {
    Self::default()
  }
}

#[async_trait]
impl SessionStore for MemorySessionStore {
  async fn load(&self, id: &str) -> StoreResult<Option<StoredSession>> {
    let live =
      |entry: &SessionEntry| (entry.expires_at > Instant::now()).then(|| entry.session.clone());
    let found = (self.inner.entries).read_sync(id, |_, entry| live(entry));
    Ok(found.flatten())
  }

  async fn create(&self, id: &str, data: Vec<u8>, ttl: Duration) -> StoreResult<bool> {
    Ok(self.insert_fresh(id, data, ttl))
  }

  async fn update(
    &self,
    id: &str,
    version: &str,
    data: Vec<u8>,
    ttl: Duration,
  ) -> StoreResult<bool> {
    let Some(mut entry) = self.inner.entries.get_sync(id) else {
      return Ok(false);
    };
    if !entry.is_live_at(version) {
      return Ok(false);
    }
    *entry.get_mut() = self.fresh(data, ttl);
    Ok(true)
  }

  async fn touch(&self, id: &str, version: &str, ttl: Duration) -> StoreResult<bool> {
    let Some(mut entry) = self.inner.entries.get_sync(id) else {
      return Ok(false);
    };
    if !entry.is_live_at(version) {
      return Ok(false);
    }
    entry.get_mut().expires_at = later(Instant::now(), ttl);
    Ok(true)
  }

  async fn rotate(
    &self,
    id: &str,
    version: &str,
    new_id: &str,
    data: Vec<u8>,
    ttl: Duration,
  ) -> StoreResult<bool> {
    let _moving = self.inner.moves.read();
    if !self.insert_fresh(new_id, data, ttl) {
      return Ok(false);
    }
    // Nobody knows the new id yet, so the session moves when the old one goes.
    let moved = (self.inner.entries).remove_if_sync(id, |entry| entry.is_live_at(version));
    if moved.is_none() {
      self.inner.entries.remove_sync(new_id);
    }
    Ok(moved.is_some())
  }

  async fn remove(&self, id: &str, version: &str) -> StoreResult<bool> {
    Ok(
      self
        .inner
        .entries
        .remove_if_sync(id, |entry| entry.session.version == version)
        .is_some(),
    )
  }

  async fn sweep(&self) -> StoreResult<()> {
    let now = Instant::now();
    self.inner.entries.retain_sync(|_, v| v.expires_at > now);
    Ok(())
  }
}

impl MemorySessionStore {
  fn fresh(&self, data: Vec<u8>, ttl: Duration) -> SessionEntry {
    let version = self.inner.versions.fetch_add(1, Ordering::Relaxed);
    SessionEntry {
      session: StoredSession {
        data,
        version: version.to_string(),
      },
      expires_at: later(Instant::now(), ttl),
    }
  }

  fn insert_fresh(&self, id: &str, data: Vec<u8>, ttl: Duration) -> bool {
    let entry = self.fresh(data, ttl);
    match self.inner.entries.entry_sync(id.to_owned()) {
      Entry::Vacant(slot) => {
        slot.insert_entry(entry);
      }
      Entry::Occupied(mut slot) => {
        if slot.get().expires_at > Instant::now() {
          return false;
        }
        *slot.get_mut() = entry;
      }
    }
    true
  }

  pub(crate) fn clear(&self) {
    let _alone = self.inner.moves.write();
    self.inner.entries.clear_sync();
  }
  pub(crate) fn retain(&self, mut keep: impl FnMut(&str, &[u8]) -> bool) {
    let _alone = self.inner.moves.write();
    self
      .inner
      .entries
      .retain_sync(|key, entry| keep(key, &entry.session.data));
  }
}
