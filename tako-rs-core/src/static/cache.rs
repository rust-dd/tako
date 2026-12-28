use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use thread_local::ThreadLocal;

use super::entry::Entry;
use super::entry::Slot;
use crate::cache::Cache;
use crate::file_io::response::FileMeta;
use crate::types::BuildHasher;

/// Bytes of paths and other bookkeeping kept besides the contents.
const MAX_REST: u64 = 8 * 1024 * 1024;

/// Entries one thread keeps its own copies of; past this its copies start over.
const THREAD_ENTRIES: usize = 2048;

type Kept = crate::cache::Kept<Entry>;

/// Where request paths lead, with the contents of small files.
pub(crate) struct FileCache {
  /// Limited by the bytes of contents, and of the rest.
  entries: Cache<Entry>,
  /// Each thread's copies of the entries it served, with counts and header values of its own,
  /// so a hit writes to nothing that other threads use. Only dropping an entry visits them all.
  copies: ThreadLocal<Box<Mutex<Copies>>>,
}

type Copies = HashMap<Key, Arc<Held>, BuildHasher>;

/// A kept entry with the counts of its own for what a response takes along.
pub(crate) struct Held {
  kept: Arc<Kept>,
  contents: [Option<(Bytes, FileMeta)>; 3],
}

impl Held {
  fn new(kept: Arc<Kept>) -> Self {
    let contents = kept.value().slots.each_ref().map(|slot| match slot {
      Slot::Memory(variant) => Some((
        Bytes::from_owner(variant.bytes.clone()),
        variant.meta.thread_copy(),
      )),
      _ => None,
    });
    Self { kept, contents }
  }

  pub(crate) fn entry(&self) -> &Entry {
    self.kept.value()
  }

  /// What the slot at `index` holds in memory.
  pub(crate) fn contents(&self, index: usize) -> Option<&(Bytes, FileMeta)> {
    self.contents[index].as_ref()
  }
}

/// A kept entry looked up by its key.
struct Key(Arc<Kept>);

impl Borrow<str> for Key {
  fn borrow(&self) -> &str {
    self.0.key()
  }
}

impl Hash for Key {
  fn hash<H: Hasher>(&self, state: &mut H) {
    self.0.key().hash(state);
  }
}

impl PartialEq for Key {
  fn eq(&self, other: &Self) -> bool {
    self.0.key() == other.0.key()
  }
}

impl Eq for Key {}

impl FileCache {
  pub(crate) fn new(capacity: u64) -> Self {
    Self {
      entries: Cache::new([capacity, MAX_REST]),
      copies: ThreadLocal::new(),
    }
  }

  pub(crate) fn capacity(&self) -> u64 {
    self.entries.limits()[0]
  }

  pub(crate) fn contains(&self, key: &str) -> bool {
    self.entries.contains(key)
  }

  /// This thread's copy of the entry for `key`, made from the shared one on first use.
  pub(crate) fn get(&self, key: &str) -> Option<Arc<Held>> {
    let mut copies = self.copies.get_or_default().lock();
    if let Some(held) = copies.get(key) {
      held.kept.touch();
      return Some(Arc::clone(held));
    }
    let kept = self.entries.get(key)?;
    if copies.len() >= THREAD_ENTRIES {
      copies.clear();
    }
    let held = Arc::new(Held::new(Arc::clone(&kept)));
    copies.insert(Key(kept), Arc::clone(&held));
    Some(held)
  }

  /// Keeps `entry` if there is room for it, and returns it for this request.
  pub(crate) fn insert(&self, key: &str, entry: Entry) -> Arc<Held> {
    let (contents, rest) = entry.memory();
    let rest = rest + (size_of::<Kept>() + 2 * key.len()) as u64;
    let kept = Arc::new(Kept::new(key, entry, [contents, rest]));
    let held = Arc::new(Held::new(Arc::clone(&kept)));
    self.forget(&self.entries.insert(kept));
    held
  }

  /// Drops the entry of `stale`, unless another one has replaced it.
  pub(crate) fn remove(&self, stale: &Held) {
    if self.entries.remove(&stale.kept) {
      self.forget(std::slice::from_ref(&stale.kept));
    }
  }

  /// Takes the threads' copies of `gone` back, which would keep the contents in memory. As `get`
  /// reads `entries` with its thread's copies locked, none is made after `gone` left them.
  fn forget(&self, gone: &[Arc<Kept>]) {
    if gone.is_empty() {
      return;
    }
    for copies in &self.copies {
      let mut copies = copies.lock();
      for old in gone {
        if (copies.get(old.key())).is_some_and(|held| Arc::ptr_eq(&held.kept, old)) {
          copies.remove(old.key());
        }
      }
    }
  }
}
