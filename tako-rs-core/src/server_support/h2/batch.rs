//! The events of one read, in memory every connection of the thread shares.

use std::cell::Cell;
use std::collections::HashSet;
use std::hash::BuildHasherDefault;

use bytes::Bytes;
use tako_rs_proto::h2::conn::Event;
use tako_rs_proto::h2::conn::IdHasher;
use tako_rs_proto::h2::conn::StreamMap;

/// A batch that grew past this many events is freed rather than kept.
const LARGEST: usize = 512;

thread_local! {
  static KEPT: Cell<Option<Box<Batch>>> = const { Cell::new(None) };
}

#[derive(Default)]
pub(super) struct Batch {
  pub(super) events: Vec<Event>,
  /// Bodies that came whole in the batch, by stream.
  pub(super) whole: StreamMap<Bytes>,
  /// Streams whose head the batch holds and whose body has not shown up in it yet.
  open: HashSet<u32, BuildHasherDefault<IdHasher>>,
}

impl Batch {
  /// Runs `f` with this thread's batch, which is empty.
  pub(super) fn with<R>(f: impl FnOnce(&mut Self) -> R) -> R {
    let mut batch = KEPT.take().unwrap_or_default();
    let result = f(&mut batch);
    // The next connection has streams of the same IDs, so nothing may stay behind.
    batch.events.clear();
    batch.whole.clear();
    if batch.events.capacity() <= LARGEST {
      KEPT.set(Some(batch));
    }
    result
  }

  /// Moves out of the events each request body that came whole, in one DATA frame, in the same
  /// batch as its head; that frame is left empty.
  pub(super) fn find_whole_bodies(&mut self) {
    for event in &mut self.events {
      match event {
        Event::Request {
          stream_id,
          end_stream: false,
          ..
        } => {
          self.open.insert(*stream_id);
        }
        Event::Data {
          stream_id,
          data,
          end_stream,
        } => {
          if self.open.remove(stream_id) && *end_stream {
            self.whole.insert(*stream_id, std::mem::take(data));
          }
        }
        Event::Trailers { stream_id, .. } | Event::Reset { stream_id, .. } => {
          self.open.remove(stream_id);
        }
        Event::Request { .. } | Event::GoAway { .. } => {}
      }
    }
    self.open.clear();
  }
}
