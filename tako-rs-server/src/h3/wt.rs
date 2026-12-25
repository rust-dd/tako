//! WebTransport on the driver: one session per connection on its CONNECT stream, over the QUIC
//! session queues and stream pumps that raw QUIC uses too.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use bytes::BytesMut;
use futures_util::future::AbortHandle;
use futures_util::future::AbortRegistration;
use futures_util::future::Abortable;
use quinn_proto::Dir;
use quinn_proto::StreamId;
use tako_rs_core::router::Mode;
use tako_rs_core::server_support::guard;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::encode_webtransport_stream;

use super::conn::Conn;
use super::conn::Ctx;
use super::conn::Stream;
use super::request::Exchange;
use super::varint;
use crate::webtransport::WebTransportClose;
use crate::webtransport::WebTransportSession;
use crate::webtransport::session;
use crate::webtransport::upgrade::SessionHandler;

const WHAT: &str = "WebTransport session handler";

/// Runs a session's handler until it returns or is aborted, then lets the session close.
async fn finished(
  run: impl Future<Output = ()>,
  registration: AbortRegistration,
  done: Arc<session::Shared>,
) {
  let _ = Abortable::new(run, registration).await;
  done.quic.handler_finished();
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
    let queues = crate::quic::Session::new(&mut self.core.quic, ctx.ready.waker(ctx.key, connect));
    let shared = session::Shared::new(connect.into(), queues);
    let session = WebTransportSession::new(Arc::clone(&shared));
    let (handle, registration) = AbortHandle::new_pair();
    let done = Arc::clone(&shared);
    let pushed = match handler {
      SessionHandler::Shared(handler) => {
        let run = guard::run(WHAT, move || handler(session));
        ctx.tasks.push(Box::pin(finished(run, registration, done)));
        Ok(())
      }
      SessionHandler::Local(handler) => {
        let run = guard::run(WHAT, move || handler(session));
        ctx
          .tasks
          .push_local(Box::pin(finished(run, registration, done)))
      }
    };
    if pushed.is_err() {
      shared.quic.handler_finished();
    }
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
      .filter(|s| u64::from(s.connect) == handoff.session_id && !s.shared.quic.is_ended());
    let Some(session) = session else {
      let code = varint(Code::H3_REQUEST_REJECTED);
      let _ = self.core.quic.recv_stream(id).stop(code);
      if id.dir() == Dir::Bi {
        let _ = self.core.quic.send_stream(id).reset(code);
      }
      return;
    };
    let waker = ctx.ready.waker(ctx.key, id);
    if let Some(pump) = session
      .shared
      .quic
      .accept(&mut self.core.quic, id, &handoff.rest, waker)
    {
      self.streams.insert(id, Stream::Wt(pump));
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
        .quic
        .push_datagram(Bytes::copy_from_slice(&datagram[len..]));
    }
  }

  /// Runs what the session's handles asked for and moves the session towards its end.
  pub(super) fn drive_session(&mut self, ctx: &mut Ctx<'_, '_, M>) {
    let Some(session) = &self.session else {
      return;
    };
    let (connect, shared) = (session.connect, Arc::clone(&session.shared));
    let header = |bidi| {
      let mut header = BytesMut::with_capacity(16);
      encode_webtransport_stream(bidi, connect.into(), &mut header);
      Some(header.freeze())
    };
    let (ready, key, streams) = (ctx.ready, ctx.key, &mut self.streams);
    shared.quic.drive(
      &mut self.core.quic,
      header,
      |id| ready.waker(key, id),
      |id, pump| {
        streams.insert(id, Stream::Wt(pump));
      },
    );
    let capsule = shared.take_capsule();
    let now = ctx.now;
    let grace = self.grace;
    let session = self.session.as_mut().expect("checked above");
    if session.phase == Phase::Active && shared.quic.is_ended() {
      session.phase = Phase::Ending(now + grace);
    }
    let returned = shared.quic.is_handler_done() && !matches!(session.phase, Phase::Closing(_));
    if returned {
      session.phase = Phase::Closing(now + grace);
      shared.end(WebTransportClose::default());
      shared.quic.discard();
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
    session.shared.quic.lose();
    for stream in self.streams.values_mut() {
      if let Stream::Wt(pump) = stream {
        pump.close();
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
