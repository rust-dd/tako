//! Memory that connections of one thread hand to each other, so an idle one holds none of it.

use std::cell::RefCell;

use super::stream::Streams;

const TABLES: usize = 16;
/// Stream tables up to this size stay with their connection, larger than `LARGEST_TABLE` are
/// freed, and those between are kept.
const SMALL_TABLE: usize = 8;
const LARGEST_TABLE: usize = 512;

thread_local! {
  static STREAMS: RefCell<Vec<Streams>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn take_streams() -> Streams {
  STREAMS.with_borrow_mut(Vec::pop).unwrap_or_default()
}

/// Gives back the table of a connection without streams.
pub(super) fn give_back_streams(streams: &mut Streams) {
  if streams.capacity() > SMALL_TABLE {
    let table = std::mem::take(streams);
    STREAMS.with_borrow_mut(|tables| {
      if tables.len() < TABLES && table.capacity() <= LARGEST_TABLE {
        tables.push(table);
      }
    });
  }
}
