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
use tako_rs_proto::h2::conn::StreamMap;

use super::wakes::Key;
use super::wakes::KeyWake;
use super::wakes::Wakes;
use crate::body::TakoBody;
use crate::server_support::guard;

const BODY: &str = "HTTP/2 response body";
/// Frames taken from the bodies per turn, so bodies that are always ready leave room for reads,
/// handlers and writes.
const TURN_FRAMES: usize = 64;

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
  slots: Vec<Slot>,
  idle: Vec<u32>,
  /// Slots of the open bodies, by stream.
  open: StreamMap<u32>,
  due: VecDeque<u32>,
  blocked: Vec<u32>,
  /// [`Connection::credited`] when `blocked` was last looked at.
  credited: u32,
}

impl Bodies {
  /// Whether no body is open and no slot of a cancelled one is left for [`poll`](Self::poll).
  pub(super) fn is_empty(&self) -> bool {
    self.open.is_empty() && self.due.is_empty()
  }

  /// Whether the next [`poll`](Self::poll) has a body to poll.
  pub(super) fn has_due(&self) -> bool {
    !self.due.is_empty()
  }

  pub(super) fn push(&mut self, wakes: &Wakes, stream_id: u32, body: TakoBody) {
    let index = self.idle.pop().unwrap_or_else(|| {
      let index = self.slots.len() as u32;
      self.slots.push(Slot {
        stream_id,
        state: State::Idle,
        body: None,
        wake: wakes.waker(Key::Body(index)),
      });
      index
    });
    let slot = &mut self.slots[index as usize];
    slot.stream_id = stream_id;
    slot.body = Some(body);
    slot.state = State::Due;
    self.open.insert(stream_id, index);
    self.due.push_back(index);
  }

  pub(super) fn woken(&mut self, index: u32) {
    if let Some(slot) = self.slots.get_mut(index as usize)
      && slot.state == State::Waiting
    {
      slot.state = State::Due;
      self.due.push_back(index);
    }
  }

  /// Drops the body of a stream that was reset.
  pub(super) fn cancel(&mut self, stream_id: u32) {
    let Some(index) = self.open.remove(&stream_id) else {
      return;
    };
    let slot = &mut self.slots[index as usize];
    slot.body = None;
    match slot.state {
      // The next poll finds it empty.
      State::Due | State::Idle => return,
      State::Blocked => self.blocked.retain(|&blocked| blocked != index),
      State::Waiting => {}
    }
    slot.state = State::Idle;
    self.idle.push(index);
  }

  /// Takes one frame from each due body in turn, up to `TURN_FRAMES` or until `backlog` bytes wait
  /// for the socket.
  pub(super) fn poll(&mut self, engine: &mut Connection, stream_buffer: usize, backlog: usize) {
    if self.credited != engine.credited() {
      self.credited = engine.credited();
      for index in self.blocked.drain(..) {
        self.slots[index as usize].state = State::Due;
        self.due.push_back(index);
      }
    }
    for _ in 0..TURN_FRAMES {
      if engine.backlog() >= backlog {
        return;
      }
      let Some(index) = self.due.pop_front() else {
        return;
      };
      let slot = &mut self.slots[index as usize];
      slot.state = slot.step(engine, stream_buffer);
      match slot.state {
        State::Due => self.due.push_back(index),
        State::Blocked => self.blocked.push(index),
        State::Waiting => {}
        State::Idle => {
          if slot.body.take().is_some() {
            self.open.remove(&slot.stream_id);
          }
          self.idle.push(index);
        }
      }
    }
  }
}

impl Slot {
  /// Takes at most one frame; `Idle` once the response is over.
  fn step(&mut self, engine: &mut Connection, stream_buffer: usize) -> State {
    let id = self.stream_id;
    let Some(body) = &mut self.body else {
      return State::Idle;
    };
    match engine.queued(id) {
      None => return State::Idle,
      Some(queued) if queued >= stream_buffer => return State::Blocked,
      Some(_) => {}
    }
    let mut cx = Context::from_waker(self.wake.arm());
    match guard::catch(BODY, || Pin::new(&mut *body).poll_frame(&mut cx)) {
      Ok(Poll::Pending) => State::Waiting,
      Ok(Poll::Ready(Some(Ok(frame)))) => match frame.into_data() {
        Ok(data) => {
          let end_stream = body.is_end_stream();
          if engine.send_data(id, data, end_stream).is_err() || end_stream {
            State::Idle
          } else {
            State::Due
          }
        }
        Err(frame) => {
          if let Ok(trailers) = frame.into_trailers() {
            super::send_trailers(engine, id, trailers);
          }
          State::Idle
        }
      },
      Ok(Poll::Ready(None)) => {
        let _ = engine.send_data(id, Bytes::new(), true);
        State::Idle
      }
      Ok(Poll::Ready(Some(Err(_)))) | Err(guard::Panicked) => {
        engine.reset(id, Reason::INTERNAL_ERROR);
        State::Idle
      }
    }
  }
}
