//! The handler futures of one HTTP/2 connection. Each slot keeps its box and its waker for later
//! streams, so a handler that waits allocates nothing.

use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use super::slots::Slots;
use super::wakes::Key;
use super::wakes::KeyWake;
use super::wakes::Wakes;
use crate::rt;
use crate::server_support::guard;
use crate::server_support::guard::internal_error;
use crate::types::Response;

const HANDLER: &str = "HTTP/2 request handler";

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
  Idle,
  /// Made, but its first poll waits until the request body that may follow in the batch is in.
  Fresh,
  Waiting,
}

struct Slot<F> {
  future: Pin<Box<Option<F>>>,
  wake: KeyWake,
  stream_id: u32,
  state: State,
}

impl<F: Future<Output = Response>> Slot<F> {
  fn new(index: u32, wakes: &Wakes) -> Self {
    Self {
      future: Box::pin(None),
      wake: wakes.waker(Key::Handler(index)),
      stream_id: 0,
      state: State::Idle,
    }
  }

  fn poll(&mut self) -> Poll<Response> {
    let mut cx = Context::from_waker(self.wake.arm());
    match self.future.as_mut().as_pin_mut() {
      Some(future) => future.poll(&mut cx),
      None => Poll::Pending,
    }
  }
}

pub(super) struct Handlers<F> {
  slots: Slots<Slot<F>>,
  /// Slots to poll next: woken, or fresh once their batch is dispatched.
  due: Vec<u32>,
  next: usize,
}

impl<F: Future<Output = Response>> Handlers<F> {
  pub(super) fn new() -> Self {
    Self {
      slots: Slots::default(),
      due: Vec::new(),
      next: 0,
    }
  }

  /// Whether no handler is fresh or waiting.
  pub(super) fn is_empty(&self) -> bool {
    self.slots.is_empty()
  }

  pub(super) fn trim(&mut self) {
    self.slots.trim();
  }

  /// Makes `stream_id`'s handler future and, when `poll`, polls it once, both under one guard;
  /// a handler that panics answers 500. `None` while the handler is fresh or waits.
  pub(super) fn start(
    &mut self,
    wakes: &Wakes,
    stream_id: u32,
    make: impl FnOnce() -> F,
    poll: bool,
  ) -> Option<Response> {
    let (index, slot) = self.slots.acquire(|index| Slot::new(index, wakes));
    slot.stream_id = stream_id;
    let outcome = guard::catch(HANDLER, || {
      slot.future.set(Some(make()));
      if poll { slot.poll() } else { Poll::Pending }
    });
    match outcome {
      Ok(Poll::Pending) => {
        slot.state = if poll { State::Waiting } else { State::Fresh };
        self.slots.bind(stream_id, index);
        if !poll {
          self.due.push(index);
        }
        None
      }
      Ok(Poll::Ready(response)) => {
        self.release(index);
        Some(response)
      }
      Err(guard::Panicked) => {
        self.release(index);
        Some(internal_error())
      }
    }
  }

  /// Queues a slot whose waker fired; [`next_done`](Self::next_done) skips an idle one.
  pub(super) fn woken(&mut self, index: u32) {
    self.due.push(index);
  }

  /// Whether a handler waits to be polled.
  pub(super) fn has_due(&self) -> bool {
    !self.due.is_empty()
  }

  /// Polls the next due handler that finishes, with its stream. Once the task's budget is spent,
  /// the others stay due, so they come before the handler that spent it in the next poll.
  pub(super) fn next_done(&mut self) -> Option<(u32, Response)> {
    while let Some(&index) = self.due.get(self.next) {
      if rt::is_spent() {
        self.due.drain(..self.next);
        self.next = 0;
        return None;
      }
      self.next += 1;
      let Some(slot) = self
        .slots
        .get(index)
        .filter(|slot| slot.state != State::Idle)
      else {
        continue;
      };
      let stream_id = slot.stream_id;
      let response = match guard::catch(HANDLER, || slot.poll()) {
        Ok(Poll::Pending) => {
          slot.state = State::Waiting;
          continue;
        }
        Ok(Poll::Ready(response)) => response,
        Err(guard::Panicked) => internal_error(),
      };
      self.slots.unbind(stream_id);
      self.release(index);
      return Some((stream_id, response));
    }
    self.due.clear();
    self.next = 0;
    None
  }

  /// Drops the handler of a stream that was reset.
  pub(super) fn cancel(&mut self, stream_id: u32) {
    if let Some(index) = self.slots.unbind(stream_id) {
      self.release(index);
    }
  }

  fn release(&mut self, index: u32) {
    if let Some(slot) = self.slots.get(index) {
      slot.future.set(None);
      slot.state = State::Idle;
      self.slots.release(index);
    }
  }
}
