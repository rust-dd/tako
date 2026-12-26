//! The handler futures of one HTTP/2 connection. Each slot keeps its box and its waker for later
//! streams, so a handler that waits allocates nothing.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;

use futures_util::task::AtomicWaker;
use tako_rs_proto::h2::conn::StreamMap;

use crate::server_support::guard;
use crate::server_support::guard::internal_error;
use crate::types::Response;

const HANDLER: &str = "HTTP/2 request handler";

/// What wakers on any thread tell the connection.
#[derive(Default)]
struct Shared {
  woken: Mutex<Vec<u32>>,
  task: AtomicWaker,
}

struct SlotWaker {
  index: u32,
  queued: AtomicBool,
  shared: Arc<Shared>,
}

impl Wake for SlotWaker {
  fn wake(self: Arc<Self>) {
    self.wake_by_ref();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    if !self.queued.swap(true, Ordering::AcqRel) {
      let mut woken = self
        .shared
        .woken
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
      woken.push(self.index);
    }
    self.shared.task.wake();
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
  Idle,
  /// Made, but its first poll waits until the request body that may follow in the batch is in.
  Fresh,
  Waiting,
}

struct Slot<F> {
  future: Pin<Box<Option<F>>>,
  wake: Arc<SlotWaker>,
  waker: Waker,
  stream_id: u32,
  state: State,
}

impl<F: Future<Output = Response>> Slot<F> {
  fn new(index: u32, shared: &Arc<Shared>) -> Self {
    let wake = Arc::new(SlotWaker {
      index,
      queued: AtomicBool::new(false),
      shared: Arc::clone(shared),
    });
    Self {
      future: Box::pin(None),
      waker: Waker::from(Arc::clone(&wake)),
      wake,
      stream_id: 0,
      state: State::Idle,
    }
  }

  fn poll(&mut self) -> Poll<Response> {
    // A waker that found the flag set did not queue the slot; the swap reads its write, so this
    // poll sees what that waker saw.
    if self.wake.queued.load(Ordering::Relaxed) {
      self.wake.queued.swap(false, Ordering::AcqRel);
    }
    let mut cx = Context::from_waker(&self.waker);
    match self.future.as_mut().as_pin_mut() {
      Some(future) => future.poll(&mut cx),
      None => Poll::Pending,
    }
  }
}

pub(super) struct Handlers<F> {
  slots: Vec<Option<Slot<F>>>,
  idle: Vec<u32>,
  holes: Vec<u32>,
  /// Slots of the fresh and waiting handlers, by stream.
  busy: StreamMap<u32>,
  /// Slots to poll next: woken, or fresh once their batch is dispatched.
  due: Vec<u32>,
  next: usize,
  /// Idle slots kept for later streams: as many as the peer may have open at once.
  spare: usize,
  shared: Arc<Shared>,
}

impl<F: Future<Output = Response>> Handlers<F> {
  pub(super) fn new(spare: usize) -> Self {
    Self {
      slots: Vec::new(),
      idle: Vec::new(),
      holes: Vec::new(),
      busy: StreamMap::default(),
      due: Vec::new(),
      next: 0,
      spare,
      shared: Arc::default(),
    }
  }

  /// Drops every handler and slot, for a connection that is over.
  pub(super) fn clear(&mut self) {
    self.slots = Vec::new();
    self.idle = Vec::new();
    self.holes = Vec::new();
    self.busy = StreamMap::default();
    self.due = Vec::new();
    self.next = 0;
  }

  /// Whether no handler is fresh or waiting.
  pub(super) fn is_empty(&self) -> bool {
    self.busy.is_empty()
  }

  /// Makes `stream_id`'s handler future and, when `poll`, polls it once, both under one guard;
  /// a handler that panics answers 500. `None` while the handler is fresh or waits.
  pub(super) fn start(
    &mut self,
    stream_id: u32,
    make: impl FnOnce() -> F,
    poll: bool,
  ) -> Option<Response> {
    let (index, slot) = self.acquire();
    slot.stream_id = stream_id;
    let outcome = guard::catch(HANDLER, || {
      slot.future.set(Some(make()));
      if poll { slot.poll() } else { Poll::Pending }
    });
    match outcome {
      Ok(Poll::Pending) => {
        slot.state = if poll { State::Waiting } else { State::Fresh };
        self.busy.insert(stream_id, index);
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

  /// Registers the connection's waker and queues the slots woken since the last call; `true`
  /// when any were. With no handler waiting, only stale wakers of idle slots can have fired.
  pub(super) fn take_woken(&mut self, cx: &Context<'_>) -> bool {
    if self.busy.is_empty() {
      return false;
    }
    self.shared.task.register(cx.waker());
    let mut woken = self
      .shared
      .woken
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
    let any = !woken.is_empty();
    if self.due.is_empty() {
      std::mem::swap(&mut *woken, &mut self.due);
    } else {
      self.due.append(&mut woken);
    }
    any
  }

  /// Polls the next due handler that finishes, with its stream.
  pub(super) fn next_done(&mut self) -> Option<(u32, Response)> {
    while let Some(&index) = self.due.get(self.next) {
      self.next += 1;
      let Some(slot) = self.slot(index).filter(|slot| slot.state != State::Idle) else {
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
      self.busy.remove(&stream_id);
      self.release(index);
      return Some((stream_id, response));
    }
    self.due.clear();
    self.next = 0;
    None
  }

  /// Drops the handler of a stream that was reset.
  pub(super) fn cancel(&mut self, stream_id: u32) {
    if let Some(index) = self.busy.remove(&stream_id) {
      self.release(index);
    }
  }

  fn slot(&mut self, index: u32) -> Option<&mut Slot<F>> {
    self.slots.get_mut(index as usize)?.as_mut()
  }

  /// An idle slot, else a new one, which allocates its box and waker once.
  fn acquire(&mut self) -> (u32, &mut Slot<F>) {
    let index = self
      .idle
      .pop()
      .or_else(|| self.holes.pop())
      .unwrap_or_else(|| {
        self.slots.push(None);
        (self.slots.len() - 1) as u32
      });
    let shared = &self.shared;
    let slot = self.slots[index as usize].get_or_insert_with(|| Slot::new(index, shared));
    (index, slot)
  }

  fn release(&mut self, index: u32) {
    let Some(slot) = self.slot(index) else {
      return;
    };
    slot.future.set(None);
    slot.state = State::Idle;
    if self.idle.len() < self.spare {
      self.idle.push(index);
    } else {
      self.slots[index as usize] = None;
      self.holes.push(index);
    }
  }
}
