use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use bytes::Bytes;
use bytes::BytesMut;
use http_body::Frame;
use parking_lot::Mutex;

use crate::types::BoxError;

/// Pieces shorter than this are copied together: kept apart, each would cost a queue entry and
/// pin the receive buffer it was cut from, many times its own size.
const COALESCE: usize = 4 << 10;

/// Feeds a request body from the connection that received it.
#[derive(Debug)]
pub struct BodySender {
  shared: Arc<Mutex<State>>,
}

/// The receiving half, stored inside [`super::TakoBody`].
#[derive(Debug)]
pub(crate) struct Receiver {
  shared: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
  chunks: VecDeque<Bytes>,
  /// Short pieces sent after the last chunk, not handed out yet.
  tail: BytesMut,
  trailers: Option<http::HeaderMap>,
  finished: bool,
  aborted: bool,
  abandoned: bool,
  consumed: usize,
  reader: Option<Waker>,
  connection: Option<Waker>,
}

/// The stream ended before its request body did.
#[derive(Debug)]
pub struct BodyAborted;

impl fmt::Display for BodyAborted {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("request body aborted")
  }
}

impl std::error::Error for BodyAborted {}

pub(crate) fn channel() -> (BodySender, Receiver) {
  let shared = Arc::new(Mutex::new(State::default()));
  (
    BodySender {
      shared: Arc::clone(&shared),
    },
    Receiver { shared },
  )
}

impl BodySender {
  pub fn send(&self, data: Bytes) {
    let mut state = self.shared.lock();
    if !state.absorb(&data) {
      state.chunks.push_back(data);
    }
    wake(&mut state.reader);
  }

  /// [`send`](Self::send) for bytes in a buffer the body must not pin: copies them once.
  pub fn send_copy(&self, data: &[u8]) {
    let mut state = self.shared.lock();
    if !state.absorb(data) {
      state.chunks.push_back(Bytes::copy_from_slice(data));
    }
    wake(&mut state.reader);
  }

  pub fn finish(&self, trailers: Option<http::HeaderMap>) {
    let mut state = self.shared.lock();
    state.finished = true;
    state.trailers = trailers;
    wake(&mut state.reader);
  }

  /// Bytes read since the last call, to return to flow control; `waker` is woken by the next
  /// read.
  pub fn take_consumed(&self, waker: &Waker) -> usize {
    let mut state = self.shared.lock();
    if !state
      .connection
      .as_ref()
      .is_some_and(|w| w.will_wake(waker))
    {
      state.connection = Some(waker.clone());
    }
    std::mem::take(&mut state.consumed)
  }

  /// Bytes not yet returned to flow control, read or not, for a stream that will not report
  /// them any more.
  pub fn take_outstanding(&self) -> usize {
    let mut state = self.shared.lock();
    let unread = state.tail.len() + state.chunks.iter().map(Bytes::len).sum::<usize>();
    std::mem::take(&mut state.consumed) + unread
  }

  /// The handler dropped the body without reading it to the end.
  #[must_use]
  pub fn is_abandoned(&self) -> bool {
    self.shared.lock().abandoned
  }
}

impl Drop for BodySender {
  fn drop(&mut self) {
    let mut state = self.shared.lock();
    if !state.finished {
      state.aborted = true;
      wake(&mut state.reader);
    }
  }
}

impl Receiver {
  pub(crate) fn poll_frame(
    &mut self,
    cx: &mut Context<'_>,
  ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
    let mut state = self.shared.lock();
    if state.chunks.is_empty() {
      state.flush_tail();
    }
    if let Some(chunk) = state.chunks.pop_front() {
      state.consumed += chunk.len();
      wake(&mut state.connection);
      return Poll::Ready(Some(Ok(Frame::data(chunk))));
    }
    if let Some(trailers) = state.trailers.take() {
      return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
    }
    if state.finished {
      return Poll::Ready(None);
    }
    if state.aborted {
      return Poll::Ready(Some(Err(Box::new(BodyAborted))));
    }
    if !state
      .reader
      .as_ref()
      .is_some_and(|w| w.will_wake(cx.waker()))
    {
      state.reader = Some(cx.waker().clone());
    }
    Poll::Pending
  }

  pub(crate) fn is_end_stream(&self) -> bool {
    let state = self.shared.lock();
    state.finished && state.chunks.is_empty() && state.tail.is_empty() && state.trailers.is_none()
  }
}

impl Drop for Receiver {
  fn drop(&mut self) {
    let mut state = self.shared.lock();
    state.abandoned = true;
    state.flush_tail();
    let unread = state
      .chunks
      .drain(..)
      .map(|chunk| chunk.len())
      .sum::<usize>();
    state.consumed += unread;
    wake(&mut state.connection);
  }
}

impl State {
  /// Copies a short piece into the tail, or drops any whose reader is gone. `false` leaves the
  /// piece to be queued as a chunk, behind the tail.
  fn absorb(&mut self, data: &[u8]) -> bool {
    if self.abandoned {
      self.consumed += data.len();
      return true;
    }
    if data.len() >= COALESCE {
      self.flush_tail();
      return false;
    }
    // Whole blocks, so pieces trickling in one at a time share an allocation.
    if self.tail.capacity() - self.tail.len() < data.len() {
      self.tail.reserve(COALESCE);
    }
    self.tail.extend_from_slice(data);
    true
  }

  fn flush_tail(&mut self) {
    if !self.tail.is_empty() {
      let piece = self.tail.split().freeze();
      self.chunks.push_back(piece);
    }
  }
}

fn wake(waker: &mut Option<Waker>) {
  if let Some(waker) = waker.take() {
    waker.wake();
  }
}
