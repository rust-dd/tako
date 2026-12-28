//! WebTransport on the driver: one session per connection on its CONNECT stream, and the
//! session's streams and datagrams moved between QUIC and the handles the handler holds.

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use bytes::BytesMut;
use futures_util::future::AbortHandle;
use futures_util::future::Abortable;
use quinn_proto::Dir;
use quinn_proto::ReadError;
use quinn_proto::StreamId;
use quinn_proto::VarInt;
use quinn_proto::WriteError;
use tako_rs_core::router::Mode;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::encode_webtransport_stream;

use super::conn::Conn;
use super::conn::Ctx;
use super::conn::Stream;
use super::request::Exchange;
use super::varint;
use crate::webtransport::BidiStream;
use crate::webtransport::RecvStream;
use crate::webtransport::WebTransportClose;
use crate::webtransport::WebTransportSession;
use crate::webtransport::session;
use crate::webtransport::stream;
use crate::webtransport::stream::WINDOW;
use crate::webtransport::upgrade::SessionHandler;

/// The driver's side of a WebTransport stream.
pub(super) struct WtStream {
  shared: Arc<stream::Shared>,
  reading: bool,
  writing: bool,
}

impl WtStream {
  /// Moves bytes both ways as far as QUIC and the handles allow; `true` once both are done.
  pub(super) fn pump(&mut self, quic: &mut quinn_proto::Connection, id: StreamId) -> bool {
    let mut state = self.shared.lock();
    if self.reading && state.reader_gone {
      let _ = quic.recv_stream(id).stop(VarInt::from_u32(0));
      self.reading = false;
    }
    if self.reading {
      match quic.recv_stream(id).read(true) {
        Ok(mut chunks) => loop {
          if state.recv_len >= WINDOW {
            state.recv_blocked = true;
            break;
          }
          match chunks.next(WINDOW) {
            // A copy, so a held chunk does not pin the receive buffer it came in.
            Ok(Some(chunk)) => state.received(Bytes::copy_from_slice(&chunk.bytes)),
            Ok(None) => {
              state.fin = true;
              break;
            }
            Err(ReadError::Blocked) => break,
            Err(ReadError::Reset(code)) => {
              state.reset = Some(code.into_inner());
              break;
            }
          }
        },
        Err(_) => state.fin = true,
      }
      if state.fin || state.reset.is_some() {
        self.reading = false;
        state.wake_reader();
      }
    }
    // Writes until QUIC says Blocked: only that registers the stream for Writable.
    while self.writing && state.stopped.is_none() && !state.send.is_empty() {
      match quic.send_stream(id).write_chunks(state.sending()) {
        Ok(written) if written.bytes > 0 => state.sent(written.chunks, written.bytes),
        Ok(_) | Err(WriteError::Blocked) => break,
        Err(WriteError::Stopped(code)) => state.stopped = Some(code.into_inner()),
        Err(WriteError::ClosedStream) => state.stopped = Some(0),
      }
    }
    if self.writing && state.stopped.is_some() {
      state.wake_writer();
      self.writing = false;
    }
    if self.writing && state.send.is_empty() && (state.finish || state.writer_gone) {
      let _ = quic.send_stream(id).finish();
      self.writing = false;
    }
    !self.reading && !self.writing
  }

  pub(super) fn stopped(&mut self, code: VarInt) {
    let mut state = self.shared.lock();
    state.stopped = Some(code.into_inner());
    state.wake_writer();
    self.writing = false;
  }

  /// The connection is gone.
  pub(super) fn close(&mut self) {
    self.shared.lock().close();
  }
}

/// The session a connection carries, and where it is in its end.
pub(super) struct Session {
  pub(super) connect: StreamId,
  shared: Arc<session::Shared>,
  handler: AbortHandle,
  phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
  Active,
  /// The session ended; the handler has until then to return.
  Ending(Instant),
  /// The handler returned and the CONNECT stream is finished; the client has until then to
  /// finish its side.
  Closing(Instant),
}

impl Session {
  pub(super) fn deadline(&self) -> Option<Instant> {
    match self.phase {
      Phase::Active => None,
      Phase::Ending(at) | Phase::Closing(at) => Some(at),
    }
  }
}

/// A stream the client opened for session `session_id`, with the bytes that came behind its
/// header.
pub(super) struct Handoff {
  pub(super) session_id: u64,
  pub(super) rest: Bytes,
}

impl<M: Mode> Conn<M> {
  /// Starts the session an accepted CONNECT carries, or hands a stream of session data to it;
  /// `None` when the stream is no longer a request stream.
  pub(super) fn take_over(
    &mut self,
    id: StreamId,
    mut exchange: Exchange,
    ctx: &mut Ctx<'_, '_, M>,
  ) -> Option<Exchange> {
    if let Some(handler) = exchange.take_accepted() {
      self.start_session(id, handler, ctx);
    }
    match exchange.take_handoff() {
      Some(handoff) => {
        self.hand_off(id, handoff, ctx);
        None
      }
      None => Some(exchange),
    }
  }

  /// The router accepted the CONNECT on `connect`, whose 2xx head is out: the handler runs.
  pub(super) fn start_session(
    &mut self,
    connect: StreamId,
    handler: SessionHandler,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    let peer = self.core.quic.remote_address();
    let shared = session::Shared::new(connect.into(), peer, ctx.ready.waker(ctx.key, connect));
    shared.lock().max_datagram = self.core.quic.datagrams().max_size();
    let future = handler(WebTransportSession::new(Arc::clone(&shared)));
    let (handle, registration) = AbortHandle::new_pair();
    let done = Arc::clone(&shared);
    ctx.tasks.push(Box::pin(async move {
      let _ = Abortable::new(future, registration).await;
      done.handler_finished();
    }));
    self.session = Some(Session {
      connect,
      shared,
      handler: handle,
      phase: Phase::Active,
    });
  }

  /// A client stream turned out to be session data: it joins the session or is refused.
  pub(super) fn hand_off(&mut self, id: StreamId, handoff: Handoff, ctx: &mut Ctx<'_, '_, M>) {
    let session = self
      .session
      .as_ref()
      .filter(|s| u64::from(s.connect) == handoff.session_id && !s.shared.is_ended());
    let Some(session) = session else {
      let code = varint(Code::H3_REQUEST_REJECTED);
      let _ = self.core.quic.recv_stream(id).stop(code);
      if id.dir() == Dir::Bi {
        let _ = self.core.quic.send_stream(id).reset(code);
      }
      return;
    };
    let shared = stream::Shared::new(ctx.ready.waker(ctx.key, id), None);
    if !handoff.rest.is_empty() {
      shared
        .lock()
        .received(Bytes::copy_from_slice(&handoff.rest));
    }
    let bidi = id.dir() == Dir::Bi;
    if bidi {
      session.shared.push_bidi(BidiStream::new(&shared));
    } else {
      session.shared.push_uni(RecvStream::new(&shared));
    }
    let mut stream = WtStream {
      shared,
      reading: true,
      writing: bidi,
    };
    if !stream.pump(&mut self.core.quic, id) {
      self.streams.insert(id, Stream::Wt(stream));
    }
  }

  /// A QUIC datagram: an HTTP datagram of the session if its quarter stream ID matches.
  pub(super) fn datagram(&self, datagram: &Bytes) {
    let Some(session) = &self.session else {
      return;
    };
    let Some((quarter, len)) = tako_rs_proto::h3::varint::decode(datagram) else {
      return;
    };
    if quarter.checked_mul(4) == Some(session.connect.into()) {
      // A copy, so a queued datagram does not pin the receive buffer it came in.
      session
        .shared
        .push_datagram(Bytes::copy_from_slice(&datagram[len..]));
    }
  }

  /// Runs what the session's handles asked for and moves the session towards its end.
  pub(super) fn drive_session(&mut self, ctx: &mut Ctx<'_, '_, M>) {
    let Some(session) = &self.session else {
      return;
    };
    let (connect, shared) = (session.connect, Arc::clone(&session.shared));
    let (datagrams, opens, capsule) = {
      let mut state = shared.lock();
      state.max_datagram = self.core.quic.datagrams().max_size();
      (
        std::mem::take(&mut state.outgoing),
        std::mem::take(&mut state.opens),
        state.capsule.take(),
      )
    };
    for datagram in datagrams {
      let _ = self.core.quic.datagrams().send(datagram, true);
    }
    self.open_streams(connect, &shared, opens, ctx);
    let now = ctx.now;
    let grace = self.grace;
    let session = self.session.as_mut().expect("checked above");
    if session.phase == Phase::Active && shared.is_ended() {
      session.phase = Phase::Ending(now + grace);
    }
    let returned = shared.is_handler_done() && !matches!(session.phase, Phase::Closing(_));
    if returned {
      session.phase = Phase::Closing(now + grace);
    }
    let expired = match session.phase {
      Phase::Ending(at) => {
        if now >= at {
          session.handler.abort();
        }
        false
      }
      Phase::Closing(at) => now >= at,
      Phase::Active => false,
    };
    if capsule.is_some() || returned {
      self.finish_connect(connect, capsule, ctx);
    }
    let closing = matches!(
      self.session.as_ref().map(|s| s.phase),
      Some(Phase::Closing(_))
    );
    let settled = closing
      && (self.closed
        || !self.streams.contains_key(&connect)
          && self.core.quic.streams().send_streams() <= usize::from(self.control.is_some()));
    if expired || settled {
      self.session = None;
      self.close(Code::H3_NO_ERROR, now);
    }
  }

  fn open_streams(
    &mut self,
    connect: StreamId,
    shared: &session::Shared,
    mut opens: std::collections::VecDeque<Arc<session::Open>>,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    while let Some(open) = opens.pop_front() {
      if open.is_abandoned() {
        continue;
      }
      let dir = if open.bidirectional {
        Dir::Bi
      } else {
        Dir::Uni
      };
      let Some(id) = self.core.quic.streams().open(dir) else {
        // Retried once the client allows more streams.
        opens.push_front(open);
        let mut state = shared.lock();
        opens.append(&mut state.opens);
        state.opens = opens;
        return;
      };
      let mut header = BytesMut::with_capacity(16);
      encode_webtransport_stream(open.bidirectional, connect.into(), &mut header);
      let stream = stream::Shared::new(ctx.ready.waker(ctx.key, id), Some(header.freeze()));
      let mut driven = WtStream {
        shared: Arc::clone(&stream),
        reading: open.bidirectional,
        writing: true,
      };
      if !driven.pump(&mut self.core.quic, id) {
        self.streams.insert(id, Stream::Wt(driven));
      }
      open.complete(Ok(stream));
    }
  }

  /// Ends the session from this side, as when the server shuts down.
  pub(super) fn end_session(&self) {
    if let Some(session) = &self.session {
      session.shared.end(WebTransportClose::default());
    }
  }

  /// The connection is gone: the session ends and its streams fail.
  pub(super) fn lose_session(&mut self) {
    let Some(session) = &self.session else {
      return;
    };
    session.shared.end(WebTransportClose::default());
    session.shared.fail_opens();
    for stream in self.streams.values_mut() {
      if let Stream::Wt(stream) = stream {
        stream.close();
      }
    }
  }

  /// Checks the CONNECT stream after a read: a close capsule or its end ends the session.
  pub(super) fn watch_connect(&mut self, id: StreamId) {
    let Some(session) = &self.session else {
      return;
    };
    if session.connect != id {
      return;
    }
    let close = match self.streams.get_mut(&id) {
      Some(Stream::Request(exchange)) => exchange.session_close(),
      _ => Some(WebTransportClose::default()),
    };
    if let Some(close) = close {
      session.shared.end(close);
    }
  }

  fn finish_connect(
    &mut self,
    connect: StreamId,
    capsule: Option<Bytes>,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    if let Some(Stream::Request(exchange)) = self.streams.get_mut(&connect) {
      exchange.close_session(&mut self.core, connect, capsule, ctx);
      if exchange.is_done() {
        self.streams.remove(&connect);
      }
    }
  }
}
