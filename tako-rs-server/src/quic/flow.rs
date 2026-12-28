//! How much a QUIC connection buffers. Its windows start small and widen only while they hold the
//! connection back, each step reserved in the process's memory budget before it is used.

use std::collections::VecDeque;
use std::ops::Deref;
use std::ops::DerefMut;
use std::time::Duration;
use std::time::Instant;

use bytes::Buf;
use bytes::Bytes;
use quinn_proto::Event;
use quinn_proto::StreamEvent;
use quinn_proto::StreamId;
use quinn_proto::Transmit;
use quinn_proto::VarInt;
use quinn_proto::WriteError;
use quinn_proto::Written;
use tako_rs_core::budget::Budget;
use tako_rs_core::budget::MemoryPool;

use super::closing;

/// What a connection buffers each way without a reservation: a first flight fits.
const START: usize = 64 << 10;
/// The first step up for receiving, past the slow start of most uploads.
const SECOND: usize = 256 << 10;
/// The most of one chunk that QUIC gets at once: it gives the room of a chunk back when all of it
/// is acknowledged, and while other streams wait, one write is a stream's turn.
const PART: usize = 128 << 10;
/// How long a send window stays wide after the last write it held back, besides four round-trips.
const LINGER: Duration = Duration::from_secs(1);

/// The widest windows a connection of a listener may get.
#[derive(Clone, Copy)]
pub(crate) struct Windows {
  send: usize,
  receive: usize,
  stream: usize,
}

impl Windows {
  pub(super) fn new(config: &crate::ServerConfig) -> Self {
    Self {
      send: config.h3_send_window,
      receive: config.h3_receive_window,
      stream: config.h3_stream_receive_window,
    }
  }

  /// Those a connection starts with.
  pub(super) fn first(self) -> Self {
    Self {
      send: self.send.min(START),
      receive: self.receive.min(START),
      ..self
    }
  }

  pub(super) fn transport(self, config: &mut quinn_proto::TransportConfig) {
    config.send_window(self.send as u64);
    config.receive_window(varint(self.receive));
    config.stream_receive_window(varint(self.stream));
  }
}

/// A QUIC connection that fits its windows to its use.
pub(crate) struct Quic {
  inner: quinn_proto::Connection,
  max: Windows,
  receive: Receiving,
  send: Sending,
  /// Reserved in the process's pool for what the windows hold past [`START`].
  held: usize,
  /// This side's stream that stays open for as long as the connection.
  control: Option<StreamId>,
  /// The client's credit for `control` is not used up, so only a full connection blocks it.
  control_tells: bool,
}

struct Receiving {
  window: usize,
  /// Bytes read since `since`; past `check`, the window may be too small.
  read: usize,
  check: usize,
  since: Instant,
  /// Streams that keep bytes in QUIC because their reader is behind: now, and at the last
  /// [`Quic::fit`].
  behind: usize,
  behind_before: usize,
}

struct Sending {
  window: usize,
  /// What unacknowledged bytes may still take, from a window that was wider.
  reserved: usize,
  /// A write found no room since the last [`Quic::fit`].
  blocked: bool,
  blocked_at: Instant,
  /// The window grew by `more` reserved bytes from `window`, and nothing was written since.
  trial: Option<Trial>,
  /// Streams with more to write, in the order they get to once there is room.
  waiting: VecDeque<StreamId>,
  /// The stream that wrote last, unless another one's turn has come since.
  writer: Option<StreamId>,
  /// That write took less than it was given: there is no room for the next one.
  short: bool,
  /// The last stream whose turn ended for want of room.
  spent: Option<StreamId>,
  /// A stream whose turn had come found no room, so it is the connection that has none.
  full: bool,
}

struct Trial {
  window: usize,
  more: usize,
}

impl Deref for Quic {
  type Target = quinn_proto::Connection;

  fn deref(&self) -> &Self::Target {
    &self.inner
  }
}

impl DerefMut for Quic {
  fn deref_mut(&mut self) -> &mut Self::Target {
    &mut self.inner
  }
}

impl Quic {
  /// `inner` has the [`first`](Windows::first) windows of `max`.
  pub(super) fn new(inner: quinn_proto::Connection, max: Windows, now: Instant) -> Self {
    let first = max.first();
    Self {
      inner,
      max,
      receive: Receiving {
        window: first.receive,
        read: 0,
        check: check(first.receive, max.receive),
        since: now,
        behind: 0,
        behind_before: 0,
      },
      send: Sending {
        window: first.send,
        reserved: first.send,
        blocked: false,
        blocked_at: now,
        trial: None,
        waiting: VecDeque::new(),
        writer: None,
        short: false,
        spent: None,
        full: false,
      },
      held: 0,
      control: None,
      control_tells: false,
    }
  }

  /// The client's address as the application sees it; sending needs the socket's own form.
  pub(crate) fn peer(&self) -> std::net::SocketAddr {
    tako_rs_core::conn_info::canonical(self.inner.remote_address())
  }

  /// The next event. QUIC alone would give all room to the stream that asked last, until its body
  /// ends; here streams take turns, and one that just began to wait goes first.
  pub(crate) fn poll(&mut self) -> Option<Event> {
    while let Some(event) = self.inner.poll() {
      let Event::Stream(StreamEvent::Writable { id }) = event else {
        return Some(event);
      };
      // QUIC only says so while the connection has room.
      self.send.full = false;
      if Some(id) == self.control {
        return Some(event);
      }
      if self.send.spent.take_if(|spent| *spent == id).is_some() {
        self.wait(id, VecDeque::push_back);
      } else {
        // The one that waits longest is reported last, and so ends up first.
        self.wait(id, VecDeque::push_front);
      }
    }
    if self.send.waiting.is_empty() {
      return None;
    }
    if self.send.full && self.has_room() == Some(false) {
      self.send.blocked = true;
      return None;
    }
    self.send.full = false;
    self.send.writer = None;
    let id = self.send.waiting.pop_front()?;
    Some(Event::Stream(StreamEvent::Writable { id }))
  }

  /// Whether QUIC takes more, if the control stream can tell. After a no, QUIC reports that stream
  /// as writable once it does; without an answer, each stream has to try. A yes puts an empty
  /// STREAM frame on the wire, and clients close a connection for many of them.
  fn has_room(&mut self) -> Option<bool> {
    let control = self.control.filter(|_| self.control_tells)?;
    let mut control = self.inner.send_stream(control);
    Some(!matches!(
      control.write_chunks(&mut []),
      Err(WriteError::Blocked)
    ))
  }

  /// `write_chunks` on stream `id`; also `Blocked` when its turn is over.
  pub(crate) fn write(
    &mut self,
    id: StreamId,
    chunks: &mut [Bytes],
  ) -> Result<Written, WriteError> {
    if self.send.writer == Some(id) && !self.send.short && !self.send.waiting.is_empty() {
      self.wait(id, VecDeque::push_back);
      return Err(WriteError::Blocked);
    }
    let mut stream = self.inner.send_stream(id);
    let part = (self.send.window / 4).clamp(1, PART);
    let whole = chunks.iter().take_while(|c| c.len() <= part).count();
    let given = match whole {
      0 => part,
      _ => chunks[..whole].iter().map(Bytes::len).sum::<usize>(),
    };
    let written = match chunks.first_mut() {
      Some(first) if whole == 0 => {
        let written = stream.write_chunks(&mut [first.slice(..part)]);
        written.map(|Written { bytes, .. }| {
          first.advance(bytes);
          Written { chunks: 0, bytes }
        })
      }
      _ => stream.write_chunks(&mut chunks[..whole]),
    };
    match &written {
      Ok(written) => {
        self.send.writer = Some(id);
        self.send.short = written.bytes < given;
        self.send.trial = None;
        // QUIC took it within the window, so no more than that is unacknowledged.
        self.release_send(self.send.window);
      }
      Err(WriteError::Blocked) => {
        self.send.blocked = true;
        if self.send.writer == Some(id) {
          self.send.spent = Some(id);
        } else {
          self.send.full = true;
        }
      }
      Err(_) => {}
    }
    written
  }

  #[cold]
  fn wait(&mut self, id: StreamId, push: fn(&mut VecDeque<StreamId>, StreamId)) {
    let waiting = &mut self.send.waiting;
    if waiting.contains(&id) {
      return;
    }
    // A client may end streams that wait, as many as it likes while it leaves no room.
    if waiting.len() >= self.inner.streams().send_streams() {
      waiting.retain(|id| self.inner.send_stream(*id).priority().is_ok());
    }
    push(waiting, id);
  }

  /// `bytes` were read from streams.
  pub(crate) fn read(&mut self, bytes: usize) {
    self.receive.read += bytes;
  }

  /// Notes whether a stream's reader is behind, where `noted` is what the last call said.
  pub(crate) fn note_behind(&mut self, noted: &mut bool, behind: bool) {
    match (std::mem::replace(noted, behind), behind) {
      (false, true) => self.receive.behind += 1,
      (true, false) => self.receive.behind -= 1,
      _ => {}
    }
  }

  /// This side opened its control stream.
  pub(crate) fn set_control(&mut self, id: StreamId) {
    self.control = Some(id);
  }

  /// This side wrote to its control stream.
  pub(crate) fn control_written(&mut self) {
    self.control_tells = true;
    self.control_tells = self.has_room() == Some(true);
  }

  /// Every stream that ends has ended, with all its bytes acknowledged.
  pub(crate) fn is_delivered(&mut self) -> bool {
    self.inner.streams().send_streams() <= usize::from(self.control.is_some())
  }

  pub(super) fn poll_transmit(
    &mut self,
    now: Instant,
    max_datagrams: usize,
    out: &mut Vec<u8>,
  ) -> Option<Transmit> {
    if self.inner.is_closed() {
      closing::with_room(|| self.inner.poll_transmit(now, max_datagrams, out))
    } else {
      self.inner.poll_transmit(now, max_datagrams, out)
    }
  }

  /// Fits the windows to what the last events showed; `true` when streams that had no room to
  /// write may have some now.
  pub(super) fn fit(&mut self, now: Instant) -> bool {
    if self.receive.read >= self.receive.check {
      self.fit_receive(now);
    }
    // What a stream keeps in QUIC must not stop the others. Its reader gets one turn to catch up.
    let behind = self.receive.behind;
    let stuck = std::mem::replace(&mut self.receive.behind_before, behind).min(behind);
    if stuck > 0 {
      self.widen_receive(stuck.saturating_mul(self.max.stream).saturating_add(START));
    }
    self.fit_send(now)
  }

  /// Doubles the receive window when a part of it lasted for less than four times that part of a
  /// round-trip: then the client may be waiting for credit.
  fn fit_receive(&mut self, now: Instant) {
    let Receiving {
      window,
      read,
      since,
      ..
    } = self.receive;
    self.receive.read = 0;
    self.receive.since = now;
    let lasted = now.duration_since(since).as_nanos();
    if lasted * (window as u128) < self.inner.rtt().as_nanos() * 4 * read as u128 {
      self.widen_receive((window * 2).max(SECOND));
    }
  }

  fn widen_receive(&mut self, window: usize) {
    let window = window.min(self.max.receive);
    if window > self.receive.window && self.reserve(window - self.receive.window) {
      self.inner.set_receive_window(varint(window));
      self.receive.window = window;
      self.receive.check = check(window, self.max.receive);
    }
  }

  fn fit_send(&mut self, now: Instant) -> bool {
    let blocked = std::mem::take(&mut self.send.blocked);
    if let Some(Trial { window, more }) = self.send.trial.take() {
      // The room stayed empty: it is the client that takes no more.
      self.set_send(window);
      self.release_send(self.send.reserved - more);
    } else if blocked {
      self.send.blocked_at = now;
      return self.widen_send();
    } else if self.send.reserved > START {
      if self.is_delivered() {
        self.set_send(self.max.first().send);
        self.release_send(self.send.window);
      } else if now.duration_since(self.send.blocked_at) >= LINGER + self.inner.rtt() * 4 {
        self.set_send(self.max.first().send);
        // A client that paused may leave nothing to write, and so no other sign that less than
        // the window is unacknowledged.
        if self.has_room() == Some(true) {
          self.release_send(self.send.window);
        }
      }
    }
    false
  }

  /// Makes room for two congestion windows: one on its way, one to follow as it is acknowledged.
  fn widen_send(&mut self) -> bool {
    let window = self.inner.congestion_state().window();
    let want = usize::try_from(window.saturating_mul(2).next_power_of_two());
    let mut want = want.unwrap_or(usize::MAX).min(self.max.send);
    while want > self.send.window {
      let more = want.saturating_sub(self.send.reserved);
      if more == 0 || self.reserve(more) {
        self.send.reserved += more;
        let window = self.send.window;
        self.send.trial = Some(Trial { window, more });
        self.set_send(want);
        return true;
      }
      want /= 2;
    }
    false
  }

  fn set_send(&mut self, window: usize) {
    self.send.window = window;
    self.inner.set_send_window(window as u64);
  }

  /// Gives back what is reserved for sending beyond `keep` bytes.
  fn release_send(&mut self, keep: usize) {
    if self.send.reserved > keep {
      let less = self.send.reserved - keep;
      self.send.reserved = keep;
      self.held -= less;
      MemoryPool::process().release(less);
    }
  }

  fn reserve(&mut self, more: usize) -> bool {
    let granted = MemoryPool::process().reserve_spare(self.held, more);
    if granted {
      self.held += more;
    }
    granted
  }
}

impl Drop for Quic {
  fn drop(&mut self) {
    if self.held > 0 {
      MemoryPool::process().release(self.held);
    }
  }
}

/// Bytes after which a receive window is looked at again.
fn check(window: usize, max: usize) -> usize {
  if window >= max {
    usize::MAX
  } else if window < SECOND {
    // Early, so the wider window reaches the client before its second flight has used this one.
    window / 4
  } else {
    window / 2
  }
}

fn varint(bytes: usize) -> VarInt {
  VarInt::from_u64(bytes as u64).unwrap_or(VarInt::MAX)
}
