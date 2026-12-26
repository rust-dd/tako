//! Memory that connections of one thread hand to each other, so an idle one holds none of it.

use std::cell::RefCell;

use super::stream::Streams;
use crate::fields::Field;

/// Field lists kept per thread: a batch opens that many streams at most by default.
const LISTS: usize = 128;
/// A list that grew past this is freed rather than kept.
const LARGEST_LIST: usize = 64;
const TABLES: usize = 16;
/// Stream tables up to this size stay with their connection, larger than `LARGEST_TABLE` are
/// freed, and those between are kept.
const SMALL_TABLE: usize = 8;
const LARGEST_TABLE: usize = 512;

thread_local! {
  static FIELDS: RefCell<Vec<Vec<Field>>> = const { RefCell::new(Vec::new()) };
  static STREAMS: RefCell<Vec<Streams>> = const { RefCell::new(Vec::new()) };
}

/// Takes back a request's field list once its fields are moved out, so a later request head on
/// this thread is decoded without allocating one.
pub fn recycle_fields(mut fields: Vec<Field>) {
  fields.clear();
  if fields.capacity() <= LARGEST_LIST {
    FIELDS.with_borrow_mut(|lists| {
      if lists.len() < LISTS {
        lists.push(fields);
      }
    });
  }
}

pub(super) fn take_fields() -> Vec<Field> {
  FIELDS
    .with_borrow_mut(Vec::pop)
    .unwrap_or_else(|| Vec::with_capacity(8))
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
