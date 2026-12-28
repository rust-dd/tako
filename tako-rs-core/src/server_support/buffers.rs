//! A per-thread pool of connection buffers: a connection takes one when it has bytes to read or
//! write and gives it back when it waits for its client, so an idle connection holds none.

use std::cell::RefCell;

use bytes::BytesMut;

/// The capacity of a fresh buffer.
pub(crate) const BUFFER: usize = 8 << 10;
/// Buffers kept per thread; enough for the connections a worker serves at once.
const DEPTH: usize = 64;
/// A buffer that grew past this is freed rather than kept.
const LARGEST: usize = 4 * BUFFER;

thread_local! {
  static POOL: RefCell<Vec<BytesMut>> = const { RefCell::new(Vec::new()) };
}

/// An empty buffer with at least [`BUFFER`] bytes free, from this thread's pool when it has one.
pub(crate) fn take() -> BytesMut {
  let mut buf = POOL
    .with(|pool| pool.borrow_mut().pop())
    .unwrap_or_default();
  buf.reserve(BUFFER);
  buf
}

/// Empties `buf` and keeps its memory for a later [`take`] on this thread; a buffer that grew
/// large, or that request bytes still share, is freed instead.
pub(crate) fn give_back(buf: &mut BytesMut) {
  let mut buf = std::mem::take(buf);
  buf.clear();
  if buf.try_reclaim(BUFFER) && buf.capacity() <= LARGEST {
    POOL.with(|pool| {
      let mut pool = pool.borrow_mut();
      if pool.len() < DEPTH {
        pool.push(buf);
      }
    });
  }
}

/// Room for the next read of a head of at most `limit` bytes: the buffer doubles up to that and
/// no further, so an oversized head costs at most the limit.
pub(crate) fn make_head_room(read: &mut BytesMut, limit: usize) {
  let len = read.len();
  if len + 4096 <= BUFFER || len >= limit {
    reserve(read, 4096);
  } else if read.capacity() - len < 4096 && !read.try_reclaim(4096) {
    move_to(read, (2 * len).min(limit));
  }
}

/// Room for a body read of about `size` bytes; `true` when that took a new block, as the last
/// one was full.
pub(crate) fn make_body_room(read: &mut BytesMut, size: usize) -> bool {
  if read.capacity() - read.len() >= 4096 || read.try_reclaim(size.max(BUFFER)) {
    return false;
  }
  if size <= BUFFER {
    reserve(read, 4096);
  } else {
    move_to(read, read.len() + size);
  }
  true
}

/// Whether bytes split off `buf`, which must have been read into, still hold its block.
pub(crate) fn is_pinned(buf: &mut BytesMut) -> bool {
  let free = buf.capacity() - buf.len();
  free > 0 && !buf.try_reclaim(free + 1)
}

fn move_to(buf: &mut BytesMut, capacity: usize) {
  let mut larger = BytesMut::with_capacity(capacity);
  larger.extend_from_slice(buf);
  give_back(buf);
  *buf = larger;
}

/// Makes room for `additional` more bytes: in place when it can, else in a fresh pooled buffer
/// while the bytes kept fit one, where `BytesMut::reserve` would double the buffer.
pub(crate) fn reserve(buf: &mut BytesMut, additional: usize) {
  if buf.capacity() - buf.len() >= additional || buf.try_reclaim(additional) {
    return;
  }
  if buf.len() + additional > BUFFER {
    buf.reserve(additional);
    return;
  }
  let mut fresh = take();
  fresh.extend_from_slice(buf);
  give_back(buf);
  *buf = fresh;
}
