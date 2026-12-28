//! A cache with two limits, such as bytes and entries. When it is full, what was not asked for
//! lately makes room.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;

use crate::types::BuildHasher;

pub(crate) struct Kept<V> {
  key: Box<str>,
  value: V,
  /// What it takes of each limit.
  cost: [u64; 2],
  /// Set by a hit, and cleared when the hand of the ring passes.
  hit: AtomicBool,
  /// Its index in the ring.
  place: AtomicUsize,
}

impl<V> Kept<V> {
  pub(crate) fn new(key: &str, value: V, cost: [u64; 2]) -> Self {
    Self {
      key: key.into(),
      value,
      cost,
      hit: AtomicBool::new(false),
      place: AtomicUsize::new(0),
    }
  }

  pub(crate) fn key(&self) -> &str {
    &self.key
  }

  pub(crate) fn value(&self) -> &V {
    &self.value
  }

  pub(crate) fn touch(&self) {
    if !self.hit.load(Ordering::Relaxed) {
      self.hit.store(true, Ordering::Relaxed);
    }
  }
}

pub(crate) struct Cache<V> {
  entries: scc::HashMap<Box<str>, Arc<Kept<V>>, BuildHasher>,
  /// Locked for every change of `entries`, never for a hit.
  ring: Mutex<Ring<V>>,
  limits: [u64; 2],
}

impl<V> Cache<V> {
  pub(crate) fn new(limits: [u64; 2]) -> Self {
    Self {
      entries: scc::HashMap::default(),
      ring: Mutex::default(),
      limits,
    }
  }

  pub(crate) fn limits(&self) -> [u64; 2] {
    self.limits
  }

  pub(crate) fn contains(&self, key: &str) -> bool {
    self.entries.contains_sync(key)
  }

  pub(crate) fn get(&self, key: &str) -> Option<Arc<Kept<V>>> {
    let kept = self.entries.read_sync(key, |_, kept| Arc::clone(kept))?;
    kept.touch();
    Some(kept)
  }

  /// Keeps `entry` if there can be room for it, in place of another one with its key, and
  /// returns the entries that had to go.
  pub(crate) fn insert(&self, entry: Arc<Kept<V>>) -> Vec<Arc<Kept<V>>> {
    let mut gone = Vec::new();
    if (entry.cost.iter().zip(self.limits)).any(|(cost, limit)| *cost > limit) {
      return gone;
    }
    let mut ring = self.ring.lock();
    if let Some(old) = (self.entries).upsert_sync(entry.key.clone(), Arc::clone(&entry)) {
      gone.push(ring.take(old.place.load(Ordering::Relaxed)));
    }
    while !ring.fits(entry.cost, self.limits) {
      let old = ring.next();
      self.entries.remove_sync(&old.key);
      gone.push(old);
    }
    ring.add(entry);
    gone
  }

  /// Drops `entry`, unless another one has replaced it.
  pub(crate) fn remove(&self, entry: &Arc<Kept<V>>) -> bool {
    let mut ring = self.ring.lock();
    let same = |kept: &mut Arc<Kept<V>>| Arc::ptr_eq(kept, entry);
    let removed = self.entries.remove_if_sync(&entry.key, same).is_some();
    if removed {
      ring.take(entry.place.load(Ordering::Relaxed));
    }
    removed
  }
}

/// The entries in a circle, of which a hand drops those without a hit since it last passed.
struct Ring<V> {
  kept: Vec<Arc<Kept<V>>>,
  hand: usize,
  cost: [u64; 2],
}

impl<V> Default for Ring<V> {
  fn default() -> Self {
    Self {
      kept: Vec::new(),
      hand: 0,
      cost: [0; 2],
    }
  }
}

impl<V> Ring<V> {
  fn fits(&self, cost: [u64; 2], limits: [u64; 2]) -> bool {
    self.cost[0] + cost[0] <= limits[0] && self.cost[1] + cost[1] <= limits[1]
  }

  fn add(&mut self, kept: Arc<Kept<V>>) {
    self.cost[0] += kept.cost[0];
    self.cost[1] += kept.cost[1];
    kept.place.store(self.kept.len(), Ordering::Relaxed);
    self.kept.push(kept);
  }

  fn take(&mut self, place: usize) -> Arc<Kept<V>> {
    let kept = self.kept.swap_remove(place);
    if let Some(moved) = self.kept.get(place) {
      moved.place.store(place, Ordering::Relaxed);
    }
    self.cost[0] -= kept.cost[0];
    self.cost[1] -= kept.cost[1];
    kept
  }

  /// The next entry to go. Hits go on meanwhile, so after one round any entry will do.
  fn next(&mut self) -> Arc<Kept<V>> {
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
