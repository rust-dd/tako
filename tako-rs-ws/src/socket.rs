use std::borrow::Cow;
use std::fmt;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::task::ready;
use std::time::Duration;
use std::time::Instant;

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use futures_util::Sink;
use futures_util::Stream;
use tako_rs_core::extractors::body::BodyReadError;
use tako_rs_core::extractors::body::Intake;
use tako_rs_core::extractors::body::Terms;
use tako_rs_core::router::Locality;
use tako_rs_core::router::Shared;
use tako_rs_core::upgrade::Upgraded;
use tako_rs_io::conn::Linger;
use tako_rs_io::conn::Writer;
use tako_rs_io::conn::buffers;
use tako_rs_io::rt;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;

use super::CloseCode;
use super::CloseFrame;
use super::Error;
use super::Message;
use super::ProtocolError;
use super::listen::Reader;
use super::protocol::Protocol;
use super::protocol::State;
use super::receiver::Limits;
use super::receiver::MAX_READ_AHEAD;
use super::runtime::Owner;
use super::wake::Fanout;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Config {
  pub limits: Limits,
  pub read_buffer_size: usize,
  pub write_buffer_size: usize,
  pub keep_alive: Option<Duration>,
}

impl Config {
  pub(crate) fn is_valid(self) -> bool {
    // Leave room for a final read chunk and frame headers within one allocation.
    let max = isize::MAX as usize - MAX_READ_AHEAD;
    (1..=MAX_READ_AHEAD).contains(&self.read_buffer_size)
      && self.write_buffer_size <= max
      && self.limits.max_frame_size <= max
      && self.limits.max_message_size <= max
      && self.keep_alive != Some(Duration::ZERO)
  }
}

impl Default for Config {
  fn default() -> Self {
    Self {
      limits: Limits {
        max_frame_size: 1 << 20,
        max_message_size: 1 << 20,
      },
      read_buffer_size: 4 * 1024,
      write_buffer_size: 64 * 1024,
      keep_alive: None,
    }
  }
}

/// Memory a message in progress takes before it counts toward the budget.
const FREE: usize = buffers::BUFFER;

pub(crate) struct Core {
  io: Option<Upgraded>,
  pub(super) read_buf: BytesMut,
  /// Frames in front of `write_buf`, whose large payloads go out from where they are.
  writer: Writer,
  write_buf: BytesMut,
  pub(super) protocol: Protocol,
  config: Config,
  terms: Terms,
  /// Set while a message past [`FREE`] waits for its peer.
  intake: Option<Intake>,
  pub(super) read_done: bool,
  /// What ended the connection while nobody waited in `recv`.
  pub(super) last: Option<Result<Message, Error>>,
  pub(super) reader: Reader,
  // Sticky, so a handler that only sends learns of a dead peer on its next send.
  write_failed: Option<io::ErrorKind>,
  /// The peer's last sign of life, only with `keep_alive`.
  heard: Option<Instant>,
  /// The socket took no more output the last time.
  stalled: bool,
  read_wake: Fanout,
  write_wake: Fanout,
  pub(crate) owner: Owner,
  pub(crate) handles: usize,
  pub(crate) driver: Option<Waker>,
  pub(crate) finished: bool,
}

impl Core {
  pub(crate) fn new(io: Upgraded, config: Config) -> Self {
    Self {
      io: Some(io),
      read_buf: BytesMut::new(),
      writer: Writer::default(),
      write_buf: BytesMut::new(),
      protocol: Protocol::new(config.limits),
      config,
      terms: Terms::default(),
      intake: None,
      read_done: false,
      last: None,
      reader: Reader::default(),
      write_failed: None,
      heard: config.keep_alive.map(|_| rt::now()),
      stalled: false,
      read_wake: Fanout::default(),
      write_wake: Fanout::default(),
      owner: Owner::default(),
      handles: 0,
      driver: None,
      finished: false,
    }
  }

  /// Puts messages in progress under the budget and pace of the upgrade request.
  pub(crate) fn under(mut self, terms: Terms) -> Self {
    self.terms = terms;
    self
  }

  pub(crate) fn close_if_open(&mut self, code: CloseCode) {
    self.protocol.close_if_open(code);
  }

  pub(crate) fn terminate(&mut self) {
    self.finished = true;
    self.read_done = true;
    self.intake = None;
    self.io = None;
    self.read_buf = BytesMut::new();
    self.writer = Writer::default();
    self.write_buf = BytesMut::new();
    self.wake_waiting();
  }

  pub(crate) fn keep_alive(&self) -> Option<Duration> {
    self.config.keep_alive
  }

  /// When the peer was last heard of, or `None` once the handler has read the end. After a
  /// quiet `period` this also reads for a handler that is busy or only sends.
  pub(crate) fn heard(
    &mut self,
    now: Instant,
    period: Duration,
    cx: &mut Context<'_>,
  ) -> Option<Instant> {
    if self.read_done {
      return None;
    }
    let heard = self.heard?;
    if now.saturating_duration_since(heard) < period {
      return Some(heard);
    }
    if self.read_buf.len() < MAX_READ_AHEAD {
      let _ = rt::poll_past_budget(rt::is_spent(), cx, |cx| self.poll_listen(cx));
    } else if !self.stalled {
      // The handler ignores its input, which may hide a pong.
      self.heard = Some(now);
    }
    self.heard
  }

  fn poll_listen(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let read = ready!(self.poll_read_more(cx))?;
    if let Some(intake) = &mut self.intake {
      intake.receive(read);
    }
    // A transport wakes only its last caller, which was not the task in `recv`.
    self.read_wake.wake_all();
    Poll::Ready(Ok(()))
  }

  pub(crate) fn ping(&mut self, cx: &mut Context<'_>) {
    let _ = self.start_send(Message::Ping(Bytes::new()));
    let _ = rt::poll_past_budget(rt::is_spent(), cx, |cx| self.poll_write_out(cx));
  }

  pub(crate) fn wake_waiting(&self) {
    self.read_wake.wake_all();
    self.write_wake.wake_all();
  }

  pub(crate) fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Message, Error>>> {
    self.reader = Reader::Nobody;
    if self.read_done || self.finished {
      return Poll::Ready(self.last.take());
    }
    loop {
      match self.protocol.decode(&mut self.read_buf) {
        Ok(Some(message)) => {
          if matches!(message, Message::Text(_) | Message::Binary(_)) {
            self.intake = None;
          }
          // Queued now, a pong keeps its place before later replies; a full buffer coalesces it.
          if message.is_ping()
            && (self.queued() == 0 || self.queued() < self.config.write_buffer_size)
          {
            self.protocol.drain_pong(&mut self.write_buf);
          }
          return Poll::Ready(Some(Ok(message)));
        }
        Ok(None) => {}
        Err(error) => {
          self.protocol.fail(error);
          return self.end(Some(Err(Error::Protocol(error))));
        }
      }
      if matches!(self.protocol.state(), State::CloseReceived | State::Closed) {
        let _ = self.poll_write_out(cx);
        return self.end(None);
      }
      if let Poll::Ready(Err(error)) = self.poll_write_out(cx) {
        return self.end(Some(Err(error)));
      }
      let Poll::Ready(read) = self.poll_read_more(cx) else {
        self.reader = if self.owner.is_current() {
          Reader::Handler
        } else {
          Reader::Other
        };
        return self.wait(cx);
      };
      match read {
        Ok(0) => {
          let reset = self.protocol.eof().err();
          return self.end(reset.map(|error| Err(Error::Protocol(error))));
        }
        Ok(read) => {
          if let Some(intake) = &mut self.intake {
            intake.receive(read);
          }
        }
        Err(error) => return self.end(Some(Err(Error::Io(error)))),
      }
    }
  }

  /// Waits for the peer, unless the message in progress takes too much memory or time.
  fn wait(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Message, Error>>> {
    let unread = match self.read_buf.len() {
      0 => 0,
      _ => self.read_buf.capacity(),
    };
    let held = self.protocol.held() + unread;
    if held <= FREE {
      self.intake = None;
      return Poll::Pending;
    }
    let intake = (self.intake).get_or_insert_with(|| Intake::new(self.terms.clone()));
    let mut proxy = Context::from_waker(self.read_wake.register(cx));
    let error = match intake.wait(&mut proxy, held) {
      Ok(()) => return Poll::Pending,
      Err(BodyReadError::TooSlow) => ProtocolError::TooSlow,
      Err(BodyReadError::TooLarge) => ProtocolError::MessageTooLarge {
        size: held,
        max: self.config.limits.max_message_size,
      },
      Err(_) => ProtocolError::Overloaded,
    };
    self.protocol.fail(error);
    self.end(Some(Err(Error::Protocol(error))))
  }

  pub(super) fn is_connected(&self) -> bool {
    self.io.is_some()
  }

  pub(super) fn end(
    &mut self,
    last: Option<Result<Message, Error>>,
  ) -> Poll<Option<Result<Message, Error>>> {
    self.read_done = true;
    self.intake = None;
    buffers::give_back(&mut self.read_buf);
    Poll::Ready(last)
  }

  pub(super) fn poll_read_more(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
    let Some(io) = &mut self.io else {
      return Poll::Ready(Ok(0));
    };

    let want = self
      .protocol
      .wanted(&self.read_buf)
      .min(MAX_READ_AHEAD)
      .max(self.config.read_buffer_size);
    if self.read_buf.is_empty() && self.read_buf.capacity() > MAX_READ_AHEAD {
      self.read_buf = BytesMut::new();
    }
    if self.read_buf.capacity() == 0 {
      self.read_buf = buffers::take();
    }
    self.read_buf.reserve(want);
    let mut proxy = Context::from_waker(self.read_wake.register(cx));
    let polled = {
      // Offering only `want` bytes bounds the work of transports that zero-fill the slice.
      let spare = self.read_buf.spare_capacity_mut();
      let len = spare.len().min(want);
      let mut buf = ReadBuf::uninit(&mut spare[..len]);
      Pin::new(io)
        .poll_read(&mut proxy, &mut buf)
        .map_ok(|()| buf.filled().len())
    };
    let Poll::Ready(filled) = polled else {
      // A socket waiting for its peer holds no read buffer; the next read takes one again.
      if self.read_buf.is_empty() {
        buffers::give_back(&mut self.read_buf);
      }
      return Poll::Pending;
    };
    let filled = filled?;
    // SAFETY: the transport initialized `filled` bytes of the spare capacity.
    unsafe { self.read_buf.set_len(self.read_buf.len() + filled) };
    if filled > 0 && self.heard.is_some() {
      self.heard = Some(rt::now());
    }
    Poll::Ready(Ok(filled))
  }

  pub(crate) fn poll_ready_send(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
    if let Some(kind) = self.write_failed {
      return Poll::Ready(Err(Error::Io(kind.into())));
    }
    if self.finished {
      return Poll::Ready(Err(Error::Closed));
    }
    // A closed connection queues nothing more, so nobody has to wait for room.
    if self.queued() < self.config.write_buffer_size || self.protocol.state() != State::Open {
      return Poll::Ready(Ok(()));
    }
    match self.poll_write_out(cx) {
      Poll::Pending if self.queued() >= self.config.write_buffer_size => Poll::Pending,
      Poll::Pending => Poll::Ready(Ok(())),
      ready @ Poll::Ready(_) => ready,
    }
  }

  pub(crate) fn start_send(&mut self, message: Message) -> Result<(), Error> {
    if let Some(kind) = self.write_failed {
      return Err(Error::Io(kind.into()));
    }
    if self.finished {
      return Err(Error::Closed);
    }
    if self.write_buf.capacity() == 0 {
      self.write_buf = buffers::take();
    }
    if let Some(payload) = self.protocol.encode(message, &mut self.write_buf)? {
      self.writer.push(self.write_buf.split().freeze());
      self.writer.push(payload);
    }
    Ok(())
  }

  pub(super) fn has_output(&self) -> bool {
    self.queued() > 0 || self.protocol.has_reply()
  }

  /// Bytes the socket has not taken yet.
  fn queued(&self) -> usize {
    self.writer.backlog() + self.write_buf.len()
  }

  pub(crate) fn poll_write_out(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
    if self.heard.is_none() {
      return self.poll_write(cx);
    }
    let queued = self.queued();
    let polled = self.poll_write(cx);
    // A full socket takes more only after the peer has read some of it.
    if self.stalled && self.queued() < queued {
      self.heard = Some(rt::now());
    }
    self.stalled = polled.is_pending();
    polled
  }

  fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
    let Some(io) = &mut self.io else {
      return Poll::Ready(Err(Error::Closed));
    };

    if let Some(kind) = self.write_failed {
      return Poll::Ready(Err(Error::Io(kind.into())));
    }
    let mut proxy = Context::from_waker(self.write_wake.register(cx));
    let result = loop {
      // A peer that never reads leaves one pong waiting instead of growing the buffer.
      let queued = self.writer.backlog() + self.write_buf.len();
      if queued == 0 || queued < self.config.write_buffer_size {
        self.protocol.drain_pong(&mut self.write_buf);
      }
      self.protocol.drain_close(&mut self.write_buf);
      if !self.writer.is_idle() {
        match ready!(self.writer.poll_write(io, &mut proxy)) {
          Ok(_) => continue,
          Err(error) => break Err(error),
        }
      }
      if self.write_buf.is_empty() {
        if self.write_buf.capacity() > 0 {
          buffers::give_back(&mut self.write_buf);
        }
        break ready!(Pin::new(&mut *io).poll_flush(&mut proxy));
      }
      match ready!(Pin::new(&mut *io).poll_write(&mut proxy, &self.write_buf)) {
        Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
        Ok(written) => self.write_buf.advance(written),
        Err(error) => break Err(error),
      }
    };
    if let Err(error) = &result {
      self.write_failed = Some(error.kind());
    }
    Poll::Ready(result.map_err(Error::Io))
  }

  /// How to wait for the peer once everything is written.
  pub(crate) fn linger(&self) -> Linger {
    let mut linger = Linger::default();
    if self.protocol.failed() {
      linger.cap();
    } else {
      linger.expect_answer();
    }
    linger
  }

  /// Closes the sending side, then waits for the peer unless it closed first.
  pub(crate) fn poll_finish(&mut self, linger: &mut Linger, cx: &mut Context<'_>) -> Poll<()> {
    let Some(io) = &mut self.io else {
      return Poll::Ready(());
    };
    let finished = if self.protocol.peer_closed() {
      Pin::new(io).poll_shutdown(cx)
    } else {
      linger.poll(io, cx)
    };
    finished.map(drop)
  }
}

/// An upgraded WebSocket connection. `send` queues frames; they go out together once the
/// handler waits, when `recv` runs out of input, past `write_buffer_size`, or on `flush`.
/// A [`Local`](tako_rs_core::router::Local) socket is `!Send` and stays on its worker.
pub struct WebSocket<L: Locality = Shared> {
  shared: L::Cell<Core>,
  protocol: Option<Cow<'static, str>>,
}

impl<L: Locality> WebSocket<L> {
  pub(crate) fn new(shared: L::Cell<Core>) -> Self {
    L::lock(&shared).handles += 1;
    Self {
      shared,
      protocol: None,
    }
  }

  pub(super) fn speaking(mut self, protocol: Option<Cow<'static, str>>) -> Self {
    self.protocol = protocol;
    self
  }

  /// The subprotocol the client and [`WebSocketUpgrade::protocols`] have in common, if any.
  ///
  /// [`WebSocketUpgrade::protocols`]: super::WebSocketUpgrade::protocols
  pub fn protocol(&self) -> Option<&str> {
    self.protocol.as_deref()
  }

  /// The next message; `None` once the connection is closed. Cancel-safe.
  pub async fn recv(&mut self) -> Option<Result<Message, Error>> {
    poll_fn(|cx| L::lock(&self.shared).poll_recv(cx)).await
  }

  /// Queues a message. Called from a task other than the handler's, it writes at once.
  pub async fn send(&mut self, message: Message) -> Result<(), Error> {
    let mut message = Some(message);
    let write_through = poll_fn(|cx| {
      let mut core = L::lock(&self.shared);
      ready!(core.poll_ready_send(cx))?;
      core.start_send(message.take().expect("send is polled until ready"))?;
      Poll::Ready(Ok::<_, Error>(!core.owner.is_current()))
    })
    .await?;
    if write_through {
      self.flush().await
    } else {
      Ok(())
    }
  }

  /// Writes every queued frame now.
  pub async fn flush(&mut self) -> Result<(), Error> {
    poll_fn(|cx| L::lock(&self.shared).poll_write_out(cx)).await
  }

  /// Sends a close frame now, or flushes the reply if the peer already closed.
  /// Repeated calls only flush; the peer's reply still arrives through `recv`.
  pub async fn close(&mut self, frame: Option<CloseFrame>) -> Result<(), Error> {
    L::lock(&self.shared).start_send(Message::Close(frame))?;
    self.flush().await
  }
}

impl<L: Locality> fmt::Debug for WebSocket<L> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("WebSocket").finish_non_exhaustive()
  }
}

impl<L: Locality> Drop for WebSocket<L> {
  fn drop(&mut self) {
    let mut core = L::lock(&self.shared);
    core.handles -= 1;
    if core.handles == 0
      && let Some(driver) = core.driver.take()
    {
      driver.wake();
    }
  }
}

impl<L: Locality> Stream for WebSocket<L> {
  type Item = Result<Message, Error>;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    L::lock(&self.shared).poll_recv(cx)
  }
}

impl<L: Locality> Sink<Message> for WebSocket<L> {
  type Error = Error;

  fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
    L::lock(&self.shared).poll_ready_send(cx)
  }

  fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), Error> {
    L::lock(&self.shared).start_send(message)
  }

  fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
    L::lock(&self.shared).poll_write_out(cx)
  }

  fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
    let mut core = L::lock(&self.shared);
    core.close_if_open(CloseCode::NORMAL);
    core.poll_write_out(cx)
  }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod send_tests;
