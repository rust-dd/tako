use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use parking_lot::Mutex;
use thread_local::ThreadLocal;

use super::entry::Entry;
use super::entry::Slot;
use crate::file_io::response::FileMeta;
use crate::types::BuildHasher;

/// Bytes of paths and other bookkeeping kept besides the contents.
const MAX_REST: u64 = 8 * 1024 * 1024;

/// Entries one thread keeps its own copies of; past this its copies start over.
const THREAD_ENTRIES: usize = 2048;

/// Where request paths lead, with the contents of small files. When it is full, what was not
/// asked for lately makes room.
pub(crate) struct FileCache {
  entries: scc::HashMap<Box<str>, Arc<Kept>, BuildHasher>,
  /// Locked for every change of `entries`, never for a hit.
  ring: Mutex<Ring>,
  /// Bytes of contents to keep.
  capacity: u64,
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
    let contents = kept.entry.slots.each_ref().map(|slot| match slot {
      Slot::Memory(variant) => Some((
        Bytes::from_owner(variant.bytes.clone()),
        variant.meta.thread_copy(),
      )),
      _ => None,
    });
    Self { kept, contents }
  }

  pub(crate) fn entry(&self) -> &Entry {
    &self.kept.entry
  }

  /// What the slot at `index` holds in memory.
  pub(crate) fn contents(&self, index: usize) -> Option<&(Bytes, FileMeta)> {
    self.contents[index].as_ref()
  }
}

struct Kept {
  key: Box<str>,
  entry: Entry,
  /// Bytes of contents, and of the rest.
  memory: (u64, u64),
  /// Set by a hit, and cleared when the hand of the ring passes.
  hit: AtomicBool,
  /// Its index in the ring.
  place: AtomicUsize,
}

/// A kept entry looked up by its key.
struct Key(Arc<Kept>);

impl Borrow<str> for Key {
  fn borrow(&self) -> &str {
    &self.0.key
  }
}

impl Hash for Key {
  fn hash<H: Hasher>(&self, state: &mut H) {
    self.0.key.hash(state);
  }
}

impl PartialEq for Key {
  fn eq(&self, other: &Self) -> bool {
    self.0.key == other.0.key
  }
}

impl Eq for Key {}

/// The entries in a circle, of which a hand drops those without a hit since it last passed.
#[derive(Default)]
struct Ring {
  kept: Vec<Arc<Kept>>,
  hand: usize,
  contents: u64,
  rest: u64,
}

impl Ring {
  fn add(&mut self, kept: Arc<Kept>) {
    self.contents += kept.memory.0;
    self.rest += kept.memory.1;
    kept.place.store(self.kept.len(), Ordering::Relaxed);
    self.kept.push(kept);
  }

  fn take(&mut self, place: usize) -> Arc<Kept> {
    let kept = self.kept.swap_remove(place);
    if let Some(moved) = self.kept.get(place) {
      moved.place.store(place, Ordering::Relaxed);
    }
    self.contents -= kept.memory.0;
    self.rest -= kept.memory.1;
    kept
  }

  /// The next entry to go. Hits go on meanwhile, so after one round any entry will do.
  fn next(&mut self) -> Arc<Kept> {
    for _ in 0..self.kept.len() {
      self.hand %= self.kept.len();
      if !self.kept[self.hand].hit.swap(false, Ordering::Relaxed) {
        break;
      }
      self.hand += 1;
    }
    self.hand %= self.kept.len();
    let next = self.take(self.hand);
    // The newest entry has taken the place, and is to stay for a round.
    self.hand += 1;
    next
  }
}

impl FileCache {
  pub(crate) fn new(capacity: u64) -> Self {
    Self {
      entries: scc::HashMap::default(),
      ring: Mutex::default(),
      capacity,
      copies: ThreadLocal::new(),
    }
  }

  pub(crate) fn capacity(&self) -> u64 {
    self.capacity
  }

  pub(crate) fn contains(&self, key: &str) -> bool {
    self.entries.contains_sync(key)
  }

  /// This thread's copy of the entry for `key`, made from the shared one on first use.
  pub(crate) fn get(&self, key: &str) -> Option<Arc<Held>> {
    let mut copies = self.copies.get_or_default().lock();
    if let Some(held) = copies.get(key) {
      if !held.kept.hit.load(Ordering::Relaxed) {
        held.kept.hit.store(true, Ordering::Relaxed);
      }
      return Some(Arc::clone(held));
    }
    let kept = self.entries.read_sync(key, |_, kept| Arc::clone(kept))?;
    kept.hit.store(true, Ordering::Relaxed);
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
    let kept = Arc::new(Kept {
      key: key.into(),
      entry,
      memory: (contents, rest),
      hit: AtomicBool::new(false),
      place: AtomicUsize::new(0),
    });
    let held = Arc::new(Held::new(Arc::clone(&kept)));
    if contents > self.capacity || rest > MAX_REST {
      return held;
    }
    let mut gone = Vec::new();
    let mut ring = self.ring.lock();
    if let Some(old) = self.entries.upsert_sync(key.into(), Arc::clone(&kept)) {
      gone.push(ring.take(old.place.load(Ordering::Relaxed)));
    }
    while !ring.kept.is_empty()
      && (ring.contents + contents > self.capacity || ring.rest + rest > MAX_REST)
    {
      let old = ring.next();
      self.entries.remove_sync(&old.key);
      gone.push(old);
    }
    ring.add(kept);
    drop(ring);
    self.forget(&gone);
    held
  }

  /// Drops the entry of `stale`, unless another one has replaced it.
  pub(crate) fn remove(&self, stale: &Held) {
    let mut ring = self.ring.lock();
    let same = |kept: &mut Arc<Kept>| Arc::ptr_eq(kept, &stale.kept);
    let Some((_, old)) = self.entries.remove_if_sync(&stale.kept.key, same) else {
      return;
    };
    ring.take(old.place.load(Ordering::Relaxed));
    drop(ring);
    self.forget(&[old]);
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
        if (copies.get(&*old.key)).is_some_and(|held| Arc::ptr_eq(&held.kept, old)) {
          copies.remove(&*old.key);
        }
      }
    }
  }
}
