use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::task::Context;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use bytes::BytesMut;
use quinn_proto::Dir;
use quinn_proto::Event as QuicEvent;
use quinn_proto::StreamEvent;
use quinn_proto::StreamId;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::TlsInfo;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::Answer;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::connection_router;
use tako_rs_core::types::Response;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::Connection as Engine;
use tako_rs_proto::h3::conn::Event;
use tako_rs_proto::h3::conn::UniStream;

use super::Http3;
use super::handlers::Handlers;
use super::request::Exchange;
use super::response::DateLine;
use super::varint;
use crate::quic::Io;
use crate::quic::Quic;
use crate::quic::Ready;
use crate::quic::StreamMap;
use crate::quic::Tasks;

/// What a connection's streams share.
pub(super) struct Core<M: Mode> {
  pub(super) quic: Quic,
  pub(super) h3: Engine,
  #[allow(
    clippy::redundant_allocation,
    reason = "each connection counts its own references instead of contending on the router's"
  )]
  pub(super) router: Arc<Arc<Router<M>>>,
  pub(super) info: ConnInfo,
  /// When to look for answered requests that their clients did not end.
  pub(super) ending: Option<Instant>,
  pub(super) half_send: Option<Duration>,
  /// When to look for responses that their clients take nothing of, while some wait.
  sending: Option<Instant>,
  /// Where a WebSocket registers; `None` when clients are offered none.
  pub(super) websockets: Option<UpgradeRegistry>,
  /// Request body bytes that handlers have not read yet.
  pub(super) uploads: Option<Arc<AtomicUsize>>,
  /// A WebTransport session was offered to the router or runs.
  #[cfg(feature = "webtransport")]
  pub(super) offered: bool,
}

impl<M: Mode> Core<M> {
  /// Response bytes wait for the client.
  pub(super) fn watch_sending(&mut self, now: Instant) {
    if self.sending.is_none() {
      self.sending = self.half_send.and_then(|half| now.checked_add(half));
    }
  }
}

/// Driver and application state a connection borrows while it handles its events.
pub(super) struct Ctx<'a, 'b, M: Mode> {
  pub(super) key: usize,
  pub(super) now: Instant,
  pub(super) cx: &'a mut Context<'b>,
  pub(super) handlers: &'a mut Handlers<Answer<M>>,
  pub(super) scratch: &'a mut Scratch,
  pub(super) ready: &'a Arc<Ready>,
  #[cfg_attr(
    not(any(feature = "signals", feature = "webtransport")),
    allow(dead_code)
  )]
  pub(super) tasks: &'a mut dyn Tasks,
}

impl<'a, 'b, M: Mode> Ctx<'a, 'b, M> {
  fn new(app: &'a mut Http3<M>, io: &'a mut Io<'_, 'b>) -> Self {
    Self {
      key: io.key,
      now: io.now,
      cx: io.cx,
      handlers: &mut app.handlers,
      scratch: &mut app.scratch,
      ready: io.ready,
      tasks: io.tasks,
    }
  }
}

/// Buffers every connection of a driver reuses.
#[derive(Default)]
pub(super) struct Scratch {
  /// Where response heads and small bodies are encoded before they are split off.
  pub(super) buf: BytesMut,
  pub(super) events: Vec<Event>,
  pub(super) date: DateLine,
}

#[allow(
  clippy::large_enum_variant,
  reason = "request streams are the common case, and boxing each would cost an allocation"
)]
pub(super) enum Stream {
  Request(Exchange),
  #[cfg(feature = "webtransport")]
  Wt(crate::quic::stream::Pump),
}

impl Stream {
  #[cfg_attr(
    not(feature = "webtransport"),
    allow(
      clippy::unnecessary_wraps,
      reason = "only WebTransport adds other streams"
    )
  )]
  pub(super) fn request(&mut self) -> Option<&mut Exchange> {
    match self {
      Self::Request(exchange) => Some(exchange),
      #[cfg(feature = "webtransport")]
      Self::Wt(_) => None,
    }
  }
}

pub(crate) struct Conn<M: Mode> {
  pub(super) core: Core<M>,
  pub(super) streams: StreamMap<Stream>,
  pub(super) uni: StreamMap<UniStream>,
  pub(super) control: Option<StreamId>,
  pub(super) control_out: Vec<Bytes>,
  /// Closed by either side: its streams are gone and it only drains.
  pub(super) closed: bool,
  /// Shutdown started, and requests may be on their way until then.
  pub(super) leaving: Option<Instant>,
  #[cfg(feature = "webtransport")]
  pub(super) session: Option<super::wt::Session>,
  #[cfg(feature = "webtransport")]
  pub(super) grace: Duration,
  #[cfg(feature = "signals")]
  opened: bool,
}

impl<M: Mode> Conn<M> {
  pub(super) fn new(quic: Quic, app: &Http3<M>) -> Self {
    let peer = quic.peer();
    Self {
      core: Core {
        quic,
        h3: Engine::new(app.engine),
        router: connection_router(&app.router),
        info: info(peer, None),
        ending: None,
        half_send: app.half_send,
        sending: None,
        websockets: app.websockets.clone(),
        uploads: None,
        #[cfg(feature = "webtransport")]
        offered: false,
      },
      streams: StreamMap::default(),
      uni: StreamMap::default(),
      control: None,
      control_out: Vec::new(),
      closed: false,
      leaving: None,
      #[cfg(feature = "webtransport")]
      session: None,
      #[cfg(feature = "webtransport")]
      grace: app.goaway_grace,
      #[cfg(feature = "signals")]
      opened: false,
    }
  }

  fn event(&mut self, event: QuicEvent, ctx: &mut Ctx<'_, '_, M>) -> Result<(), Code> {
    match event {
      QuicEvent::HandshakeDataReady => {
        let sni = self
          .core
          .quic
          .crypto_session()
          .handshake_data()
          .and_then(|data| {
            data
              .downcast::<quinn_proto::crypto::rustls::HandshakeData>()
              .ok()
          })
          .and_then(|data| data.server_name);
        self.core.info = info(self.core.quic.peer(), sni);
      }
      QuicEvent::Connected => {
        self.open_control();
        #[cfg(feature = "signals")]
        self.signal(true, ctx.tasks);
      }
      QuicEvent::ConnectionLost { .. } => self.shut(),
      QuicEvent::Stream(StreamEvent::Opened { dir: Dir::Bi }) => {
        while let Some(id) = self.core.quic.streams().accept(Dir::Bi) {
          self.accept(id, ctx)?;
        }
      }
      QuicEvent::Stream(StreamEvent::Opened { dir: Dir::Uni }) => {
        while let Some(id) = self.core.quic.streams().accept(Dir::Uni) {
          self.uni.insert(id, UniStream::new());
          self.read_uni(id, ctx)?;
        }
      }
      QuicEvent::Stream(StreamEvent::Readable { id }) => {
        if self.uni.contains_key(&id) {
          self.read_uni(id, ctx)?;
        } else {
          self.on_stream(id, ctx, |x, core, ctx| x.read(core, id, ctx))?;
        }
      }
      QuicEvent::Stream(StreamEvent::Writable { id }) => {
        if Some(id) == self.control {
          self.flush_control();
        } else {
          self.on_stream(id, ctx, |x, core, ctx| {
            x.writable(core, id, ctx);
            Ok(())
          })?;
        }
      }
      QuicEvent::Stream(StreamEvent::Stopped { id, error_code }) => {
        // QUIC leaves the answer to us, and keeps the stream until its end is acknowledged.
        if Some(id) != self.control {
          let _ = self.core.quic.send_stream(id).reset(error_code);
        }
        match self.streams.get_mut(&id) {
          Some(Stream::Request(exchange)) => {
            exchange.stopped(&mut self.core, id);
            exchange.note_behind(&mut self.core.quic);
            if exchange.is_done() {
              self.streams.remove(&id);
            }
          }
          #[cfg(feature = "webtransport")]
          Some(Stream::Wt(stream)) => stream.stopped(error_code),
          None => {}
        }
      }
      QuicEvent::Stream(StreamEvent::Available { dir: Dir::Uni }) if self.control.is_none() => {
        self.open_control();
      }
      QuicEvent::Stream(StreamEvent::Finished { .. } | StreamEvent::Available { .. }) => {}
      QuicEvent::DatagramReceived => {
        while let Some(datagram) = self.core.quic.datagrams().recv() {
          #[cfg(feature = "webtransport")]
          self.datagram(&datagram);
          #[cfg(not(feature = "webtransport"))]
          drop(datagram);
        }
      }
      QuicEvent::DatagramsUnblocked => {}
    }
    Ok(())
  }

  fn accept(&mut self, id: StreamId, ctx: &mut Ctx<'_, '_, M>) -> Result<(), Code> {
    match self.core.h3.accept_request(id.into()) {
      Ok(recv) => {
        let mut exchange = Exchange::new(recv);
        let result = exchange.read(&mut self.core, id, ctx);
        exchange.note_behind(&mut self.core.quic);
        self.settle(id, exchange, ctx);
        result?;
      }
      Err(code) => {
        let _ = self.core.quic.send_stream(id).reset(varint(code));
        let _ = self.core.quic.recv_stream(id).stop(varint(code));
      }
    }
    Ok(())
  }

  /// Runs `f` on request stream `id`, or moves the bytes of a WebTransport stream.
  fn on_stream(
    &mut self,
    id: StreamId,
    ctx: &mut Ctx<'_, '_, M>,
    f: impl FnOnce(&mut Exchange, &mut Core<M>, &mut Ctx<'_, '_, M>) -> Result<(), Code>,
  ) -> Result<(), Code> {
    let Some(stream) = self.streams.get_mut(&id) else {
      return Ok(());
    };
    let Some(exchange) = stream.request() else {
      #[cfg(feature = "webtransport")]
      if let Stream::Wt(stream) = stream
        && stream.pump(&mut self.core.quic, id)
      {
        self.streams.remove(&id);
      }
      return Ok(());
    };
    let result = f(exchange, &mut self.core, ctx);
    exchange.note_behind(&mut self.core.quic);
    if (exchange.is_done() || exchange.has_news())
      && let Some(Stream::Request(exchange)) = self.streams.remove(&id)
    {
      self.settle(id, exchange, ctx);
    }
    #[cfg(feature = "webtransport")]
    self.watch_connect(id);
    result
  }

  /// Keeps a request stream that is not done, after it may have become WebTransport's.
  fn settle(&mut self, id: StreamId, exchange: Exchange, ctx: &mut Ctx<'_, '_, M>) {
    #[cfg(feature = "webtransport")]
    let Some(exchange) = self.take_over(id, exchange, ctx) else {
      return;
    };
    #[cfg(not(feature = "webtransport"))]
    let _ = ctx;
    if !exchange.is_done() {
      self.streams.insert(id, Stream::Request(exchange));
    }
  }

  /// Closes the connection with `code` and drops every stream.
  pub(super) fn close(&mut self, code: Code, now: Instant) {
    if !self.closed {
      self.core.quic.close(now, varint(code), Bytes::new());
      self.shut();
    }
  }

  fn shut(&mut self) {
    self.closed = true;
    self.leaving = None;
    #[cfg(feature = "webtransport")]
    self.lose_session();
    for exchange in self.streams.values_mut().filter_map(Stream::request) {
      exchange.abort();
    }
    self.streams.clear();
    self.uni.clear();
  }

  /// Stops the requests that were answered a while ago and that their clients left open.
  fn stop_unended(&mut self, now: Instant) {
    let core = &mut self.core;
    core.ending = None;
    self.streams.retain(|&id, stream| {
      let Some(exchange) = stream.request() else {
        return true;
      };
      let until = exchange.ending(core, id, now);
      core.ending = core.ending.into_iter().chain(until).min();
      !exchange.is_done()
    });
  }

  /// Resets the responses that their clients left untouched for too long.
  fn cut_stalled(&mut self, now: Instant) {
    let core = &mut self.core;
    core.sending = None;
    self.streams.retain(|&id, stream| {
      let Some(exchange) = stream.request() else {
        return true;
      };
      if exchange.is_held() {
        exchange.count_stall(core, id);
        core.watch_sending(now);
      }
      !exchange.is_done()
    });
  }

  #[cfg(feature = "signals")]
  fn signal(&mut self, opened: bool, tasks: &mut dyn Tasks) {
    let peer = self.core.quic.peer();
    crate::quic::signal(tasks, &mut self.opened, peer, opened, "h3");
  }
}

impl<M: Mode> crate::quic::Conn<Http3<M>> for Conn<M> {
  fn quic(&mut self) -> &mut Quic {
    &mut self.core.quic
  }

  fn process(&mut self, app: &mut Http3<M>, io: &mut Io<'_, '_>) {
    let mut ctx = Ctx::new(app, io);
    while let Some(event) = self.core.quic.poll() {
      if let Err(code) = self.event(event, &mut ctx) {
        self.close(code, ctx.now);
      }
    }
    if self.core.ending.is_some_and(|at| at <= ctx.now) {
      self.stop_unended(ctx.now);
    }
    if self.core.sending.is_some_and(|at| at <= ctx.now) {
      self.cut_stalled(ctx.now);
    }
    #[cfg(feature = "webtransport")]
    self.drive_session(&mut ctx);
  }

  fn wake(&mut self, id: Option<StreamId>, app: &mut Http3<M>, io: &mut Io<'_, '_>) {
    let Some(id) = id else {
      return;
    };
    let mut ctx = Ctx::new(app, io);
    if let Err(code) = self.on_stream(id, &mut ctx, |x, core, ctx| x.wake(core, id, ctx)) {
      self.close(code, ctx.now);
    }
    #[cfg(feature = "webtransport")]
    if self
      .session
      .as_ref()
      .is_some_and(|session| session.connect == id)
    {
      self.drive_session(&mut ctx);
    }
  }

  /// The handler of stream `id` returned.
  fn done(&mut self, done: (StreamId, Response), app: &mut Http3<M>, io: &mut Io<'_, '_>) {
    let (id, response) = done;
    let mut ctx = Ctx::new(app, io);
    let _ = self.on_stream(id, &mut ctx, |x, core, ctx| {
      x.respond(core, id, response, ctx);
      Ok(())
    });
  }

  /// That of a session's end, of a request's, of a response nobody takes or of the wait before a
  /// shutdown.
  fn deadline(&mut self) -> Option<Instant> {
    #[cfg(feature = "webtransport")]
    let session = self.session.as_ref().and_then(super::wt::Session::deadline);
    #[cfg(not(feature = "webtransport"))]
    let session = None;
    session
      .into_iter()
      .chain(self.core.ending)
      .chain(self.core.sending)
      .chain(self.leaving)
      .min()
  }

  fn is_running(&self) -> bool {
    #[cfg(feature = "webtransport")]
    return self.session.is_some();
    #[cfg(not(feature = "webtransport"))]
    false
  }

  fn is_busy(&mut self) -> bool {
    self.streams.values().any(|stream| match stream {
      Stream::Request(exchange) => exchange.is_busy(),
      #[cfg(feature = "webtransport")]
      Stream::Wt(_) => true,
    }) || !self.core.quic.is_delivered()
  }

  fn go_away(&mut self, now: Instant) {
    self.announce_goaway(now);
  }

  fn drain(&mut self, expired: bool, now: Instant) -> bool {
    if self.closed || (!expired && self.leaving.is_some_and(|until| now < until)) {
      return false;
    }
    if !expired && self.is_busy() {
      let heard = self.leaving.take().is_some();
      if heard {
        self.finish_goaway();
      }
      return heard;
    }
    self.close(Code::H3_NO_ERROR, now);
    true
  }

  fn finish(&mut self, io: &mut Io<'_, '_>) {
    #[cfg(feature = "signals")]
    self.signal(false, io.tasks);
    #[cfg(not(feature = "signals"))]
    let _ = io;
  }
}

fn info(peer: SocketAddr, sni: Option<String>) -> ConnInfo {
  let mut tls = TlsInfo::default();
  tls.alpn = Some(Bytes::from_static(b"h3"));
  tls.sni = sni.map(Arc::from);
  tls.version = Some("TLSv1.3");
  ConnInfo::h3(peer, tls)
}
