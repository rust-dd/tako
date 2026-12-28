use std::collections::VecDeque;

use bytes::Bytes;

/// Bytes RFC 7541 charges per entry on top of its name and value.
const ENTRY_OVERHEAD: usize = 32;

pub(crate) fn entry_size(name: &[u8], value: &[u8]) -> usize {
  name.len() + value.len() + ENTRY_OVERHEAD
}

/// The HPACK dynamic table (RFC 7541, section 4): newest entry first, evicting from the back.
#[derive(Debug)]
pub(crate) struct Table {
  entries: VecDeque<(Bytes, Bytes)>,
  size: usize,
  max_size: usize,
}

impl Table {
  pub(crate) fn new(max_size: usize) -> Self {
    Self {
      entries: VecDeque::new(),
      size: 0,
      max_size,
    }
  }

  /// Entry by dynamic index, 0 being the newest.
  pub(crate) fn get(&self, index: usize) -> Option<&(Bytes, Bytes)> {
    self.entries.get(index)
  }

  pub(crate) fn position(&self, name: &[u8], value: &[u8]) -> Option<usize> {
    self
      .entries
      .iter()
      .position(|(n, v)| n.len() == name.len() && v == value && n == name)
  }

  pub(crate) fn max_size(&self) -> usize {
    self.max_size
  }

  /// Adds an entry; one larger than the whole table empties it instead (section 4.4).
  pub(crate) fn insert(&mut self, name: Bytes, value: Bytes) {
    let size = entry_size(&name, &value);
    if size > self.max_size {
      self.evict_to(0);
      return;
    }
    self.evict_to(self.max_size - size);
    self.size += size;
    self.entries.push_front((name, value));
  }

  pub(crate) fn resize(&mut self, max_size: usize) {
    self.max_size = max_size;
    self.evict_to(max_size);
  }

  fn evict_to(&mut self, limit: usize) {
    while self.size > limit {
      let Some((name, value)) = self.entries.pop_back() else {
        break;
      };
      self.size -= entry_size(&name, &value);
    }
  }
}
