//! The response bodies of one HTTP/2 connection that are still being produced. Each has its own
//! waker, so only bodies with something to say are polled.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use http_body::Body;
use tako_rs_proto::h2::Reason;
use tako_rs_proto::h2::conn::Connection;

use super::slots::Slots;
use super::wakes::Key;
use super::wakes::KeyWake;
use super::wakes::Wakes;
use crate::body::TakoBody;
use crate::rt;
use crate::server_support::guard;

const BODY: &str = "HTTP/2 response body";
/// Frames taken from the bodies per turn, so bodies that are always ready leave room for reads,
/// handlers and writes.
const TURN_FRAMES: usize = 64;
/// Polls of the bodies per turn: more than frames, since short pieces share those.
const TURN_POLLS: usize = 256;
/// Response bytes that short pieces of one body may share a DATA frame up to.
const SHARED: usize = 2 << 10;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
  Idle,
  /// In `due`.
  Due,
  /// In `blocked`: its stream holds all the bytes it may until the peer opens a window.
  Blocked,
  /// Returned `Pending`; its waker makes it due.
  Waiting,
}

struct Slot {
  stream_id: u32,
  state: State,
  /// `None` once the stream is gone; the slot is free when no list holds it either.
  body: Option<TakoBody>,
  wake: KeyWake,
}

#[derive(Default)]
pub(super) struct Bodies {
  slots: Slots<Slot>,
  due: VecDeque<u32>,
  blocked: Vec<u32>,
  /// [`Connection::credited`] when `blocked` was last looked at.
  credited: u32,
  /// Handlers spent the budget of the last poll while bodies were due, so these go first.
  pub(super) first: bool,
}

impl Bodies {
  /// Whether no body is open and no slot of a cancelled one is left for [`poll`](Self::poll).
  pub(super) fn is_empty(&self) -> bool {
    self.slots.is_empty() && self.due.is_empty()
  }

  pub(super) fn trim(&mut self) {
    self.slots.trim();
  }

  /// Whether the next [`poll`](Self::poll) has a body to poll.
  pub(super) fn has_due(&self) -> bool {
    !self.due.is_empty()
  }

  pub(super) fn push(&mut self, wakes: &Wakes, stream_id: u32, body: TakoBody) {
    let (index, slot) = self.slots.acquire(|index| Slot {
      stream_id,
      state: State::Idle,
      body: None,
      wake: wakes.waker(Key::Body(index)),
    });
    slot.stream_id = stream_id;
    slot.body = Some(body);
    slot.state = State::Due;
    self.slots.bind(stream_id, index);
    self.due.push_back(index);
  }

  pub(super) fn woken(&mut self, index: u32) {
    if let Some(slot) = self.slots.get(index)
      && slot.state == State::Waiting
    {
      slot.state = State::Due;
      self.due.push_back(index);
    }
  }

  /// Drops the body of a stream that is gone.
  pub(super) fn cancel(&mut self, stream_id: u32) {
    let Some(index) = self.slots.unbind(stream_id) else {
      return;
    };
    let Some(slot) = self.slots.get(index) else {
      return;
    };
    slot.body = None;
    match slot.state {
      // The next poll finds it empty.
      State::Due | State::Idle => return,
      State::Blocked => self.blocked.retain(|&blocked| blocked != index),
      State::Waiting => {}
    }
    slot.state = State::Idle;
    self.slots.release(index);
  }

  /// Takes a frame, or some short ones, from each due body in turn, up to `TURN_FRAMES`, until
  /// `backlog` bytes wait for the socket or the task's budget is spent.
  pub(super) fn poll(&mut self, engine: &mut Connection, stream_buffer: usize, backlog: usize) {
    if self.credited != engine.credited() {
      self.credited = engine.credited();
      for index in self.blocked.drain(..) {
        if let Some(slot) = self.slots.get(index) {
          slot.state = State::Due;
          self.due.push_back(index);
        }
      }
    }
    let mut spent = rt::is_spent();
    let mut polls = TURN_POLLS;
    for _ in 0..TURN_FRAMES {
      if spent || polls == 0 || engine.backlog() >= backlog {
        return;
      }
      let Some(index) = self.due.pop_front() else {
        return;
      };
      let Some(slot) = self.slots.get(index) else {
        continue;
      };
      slot.state = slot.step(engine, stream_buffer, &mut polls);
      match slot.state {
        State::Due => self.due.push_back(index),
        State::Blocked => self.blocked.push(index),
        State::Waiting => spent = rt::is_spent(),
        State::Idle => {
          let stream_id = slot.stream_id;
          if slot.body.take().is_some() {
            self.slots.unbind(stream_id);
          }
          self.slots.release(index);
        }
      }
    }
  }
}

impl Slot {
  /// Takes one frame, or short ones as long as they are ready, which share a DATA frame: clients
  /// close a connection for many small ones. `Idle` once the response is over.
  fn step(&mut self, engine: &mut Connection, stream_buffer: usize, polls: &mut usize) -> State {
    let id = self.stream_id;
    let Some(body) = &mut self.body else {
      return State::Idle;
    };
    let room = match engine.queued(id) {
      None => return State::Idle,
      Some(queued) if queued >= stream_buffer => return State::Blocked,
      Some(queued) => (stream_buffer - queued).min(SHARED),
    };
    let mut cx = Context::from_waker(self.wake.arm());
    let mut short = Short::default();
    let open = loop {
      *polls = polls.saturating_sub(1);
      match guard::catch(BODY, || Pin::new(&mut *body).poll_frame(&mut cx)) {
        Ok(Poll::Pending) => {
          if short.send(engine, id, false) {
            return State::Waiting;
          }
          break false;
        }
        Ok(Poll::Ready(Some(Ok(frame)))) => match frame.into_data() {
          Ok(data) => {
            let end_stream = body.is_end_stream();
            let total = short.len() + data.len();
            if total < room && *polls > 0 && !end_stream {
              short.push(data);
              continue;
            }
            if total <= SHARED {
              short.push(data);
              break short.send(engine, id, end_stream);
            }
            break short.send(engine, id, false)
              && engine.send_data(id, data, end_stream).is_ok()
              && !end_stream;
          }
          Err(frame) => {
            if short.send(engine, id, false)
              && let Ok(trailers) = frame.into_trailers()
            {
              super::send_trailers(engine, id, trailers);
            }
            break false;
          }
        },
        Ok(Poll::Ready(None)) => break short.send(engine, id, true),
        Ok(Poll::Ready(Some(Err(_)))) | Err(guard::Panicked) => {
          short.send(engine, id, false);
          engine.reset(id, Reason::INTERNAL_ERROR);
          break false;
        }
      }
    };
    if open { State::Due } else { State::Idle }
  }
}

/// Short pieces of one body on their way into a shared DATA frame.
#[derive(Default)]
struct Short {
  /// The only piece so far, which goes out as it is.
  first: Bytes,
  rest: Vec<u8>,
}

impl Short {
  fn len(&self) -> usize {
    self.first.len() + self.rest.len()
  }

  fn push(&mut self, data: Bytes) {
    if self.len() == 0 {
      self.first = data;
      return;
    }
    if self.rest.is_empty() {
      self.rest.reserve(SHARED);
      self
        .rest
        .extend_from_slice(&std::mem::take(&mut self.first));
    }
    self.rest.extend_from_slice(&data);
  }

  /// Sends the pieces, if any; `false` once the response is over or its stream gone.
  fn send(self, engine: &mut Connection, id: u32, end_stream: bool) -> bool {
    if self.len() == 0 && !end_stream {
      return true;
    }
    let sent = if self.rest.is_empty() {
      engine.send_data(id, self.first, end_stream)
    } else {
      engine.send_data_owned(id, self.rest, end_stream)
    };
    sent.is_ok() && !end_stream
  }
}
