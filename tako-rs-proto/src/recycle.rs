//! Header maps that the messages of one thread hand to each other, so most need no new one.

use std::cell::RefCell;

use http::HeaderMap;

/// Maps kept per thread: a batch of HTTP/2 frames opens that many streams at most by default.
const DEPTH: usize = 128;
/// A map with room for more fields than this is freed rather than kept.
const LARGEST: usize = 96;

thread_local! {
  static HEADERS: RefCell<Vec<HeaderMap>> = const { RefCell::new(Vec::new()) };
}

/// Clears `headers` and keeps it for a later message on this thread.
pub fn recycle_headers(mut headers: HeaderMap) {
  if headers.capacity() == 0 || headers.capacity() > LARGEST {
    return;
  }
  headers.clear();
  HEADERS.with_borrow_mut(|pool| {
    if pool.len() < DEPTH {
      pool.push(headers);
    }
  });
}

/// Takes a cleared header map from this thread's pool, or a new empty one.
#[must_use]
pub fn take_headers() -> HeaderMap {
  HEADERS.with_borrow_mut(Vec::pop).unwrap_or_default()
}
