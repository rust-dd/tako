use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::hash::Hasher;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::Context;
use std::time::Instant;

use bytes::Bytes;
use bytes::BytesMut;
use futures_util::stream::FuturesUnordered;
use http::HeaderValue;
use quinn_proto::Dir;
use quinn_proto::Event as QuicEvent;
use quinn_proto::StreamEvent;
use quinn_proto::StreamId;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::TlsInfo;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::Answer;
use tako_rs_core::server_support::connection_router;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::Connection as Engine;
use tako_rs_proto::h3::conn::Error;
use tako_rs_proto::h3::conn::Event;
use tako_rs_proto::h3::conn::UniEvent;
use tako_rs_proto::h3::conn::UniKind;
use tako_rs_proto::h3::conn::UniStream;

use super::Settings;
use super::Task;
use super::handlers::Handlers;
use super::request::Exchange;
use super::varint;
use super::wake::Ready;

/// Streams by ID: peers cannot pick colliding IDs, as each new one must be the next.
type StreamMap<V> = HashMap<StreamId, V, BuildHasherDefault<IdHasher>>;

#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
  fn finish(&self) -> u64 {
    self.0
  }

  fn write(&mut self, bytes: &[u8]) {
    for &byte in bytes {
      self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
  }

  fn write_u64(&mut self, id: u64) {
    self.0 = id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
  }
}

/// What a connection's streams share.
pub(super) struct Core<M: Mode> {
  pub(super) quic: quinn_proto::Connection,
  pub(super) h3: Engine,
  #[allow(
    clippy::redundant_allocation,
    reason = "each connection counts its own references instead of contending on the router's"
  )]
  pub(super) router: Arc<Arc<Router<M>>>,
  pub(super) info: ConnInfo,
}

/// Driver state a connection borrows while it handles its events.
pub(super) struct Ctx<'a, 'b, M: Mode> {
  pub(super) key: usize,
  pub(super) now: Instant,
  pub(super) cx: &'a mut Context<'b>,
  pub(super) handlers: &'a mut Handlers<Answer<M>>,
  pub(super) scratch: &'a mut Scratch,
  pub(super) ready: &'a Arc<Ready>,
  #[cfg_attr(not(feature = "signals"), allow(dead_code))]
  pub(super) tasks: &'a mut FuturesUnordered<Task>,
}

/// Buffers every connection of a driver reuses.
#[derive(Default)]
pub(super) struct Scratch {
  /// Where response heads and small bodies are encoded before they are split off.
  pub(super) buf: BytesMut,
  pub(super) events: Vec<Event>,
  /// One `Date` value per driver poll.
  pub(super) date: Option<HeaderValue>,
}

pub(super) struct Conn<M: Mode> {
  pub(super) core: Core<M>,
  streams: StreamMap<Exchange>,
  uni: StreamMap<UniStream>,
  control: Option<StreamId>,
  control_out: Vec<Bytes>,
  /// The deadline this connection has in the driver's timer set.
  pub(super) timer: Option<Instant>,
  pub(super) dirty: bool,
  /// Closed by either side: its streams are gone and it only drains.
  pub(super) closed: bool,
  #[cfg(feature = "signals")]
  opened: bool,
}

impl<M: Mode> Conn<M> {
  pub(super) fn new(
    quic: quinn_proto::Connection,
    router: &Arc<Router<M>>,
    settings: &Settings,
  ) -> Self {
    let peer = quic.remote_address();
    Self {
      core: Core {
        quic,
        h3: Engine::new(settings.engine),
        router: connection_router(router),
        info: info(peer, None),
      },
      streams: StreamMap::default(),
      uni: StreamMap::default(),
      control: None,
      control_out: Vec::new(),
      timer: None,
      dirty: false,
      closed: false,
      #[cfg(feature = "signals")]
      opened: false,
    }
  }

  /// Handles every event QUIC has for this connection.
  pub(super) fn process(&mut self, ctx: &mut Ctx<'_, '_, M>) {
    while let Some(event) = self.core.quic.poll() {
      if let Err(code) = self.event(event, ctx) {
        self.close(code, ctx.now);
      }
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
        self.core.info = info(self.core.quic.remote_address(), sni);
      }
      QuicEvent::Connected => {
        self.open_control();
        #[cfg(feature = "signals")]
        self.signal(true, ctx);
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
          self.read_uni(id)?;
        }
      }
      QuicEvent::Stream(StreamEvent::Readable { id }) => match id.dir() {
        Dir::Bi => self.on_stream(id, |x, core| x.read(core, id, ctx))?,
        Dir::Uni => self.read_uni(id)?,
      },
      QuicEvent::Stream(StreamEvent::Writable { id }) => {
        if Some(id) == self.control {
          self.flush_control();
        } else {
          self.on_stream(id, |x, core| {
            x.writable(core, id, ctx);
            Ok(())
          })?;
        }
      }
      QuicEvent::Stream(StreamEvent::Stopped { id, .. }) => self.on_stream(id, |x, core| {
        x.stopped(core, id);
        Ok(())
      })?,
      QuicEvent::Stream(StreamEvent::Available { dir: Dir::Uni }) if self.control.is_none() => {
        self.open_control();
      }
      QuicEvent::Stream(StreamEvent::Finished { .. } | StreamEvent::Available { .. }) => {}
      QuicEvent::DatagramReceived => while self.core.quic.datagrams().recv().is_some() {},
      QuicEvent::DatagramsUnblocked => {}
    }
    Ok(())
  }

  fn accept(&mut self, id: StreamId, ctx: &mut Ctx<'_, '_, M>) -> Result<(), Code> {
    match self.core.h3.accept_request(id.into()) {
      Ok(recv) => {
        let mut exchange = Exchange::new(recv);
        exchange.read(&mut self.core, id, ctx)?;
        if !exchange.is_done() {
          self.streams.insert(id, exchange);
        }
      }
      Err(code) => {
        let _ = self.core.quic.send_stream(id).reset(varint(code));
        let _ = self.core.quic.recv_stream(id).stop(varint(code));
      }
    }
    Ok(())
  }

  /// Runs `f` on stream `id`, forgetting the stream once it is done.
  fn on_stream(
    &mut self,
    id: StreamId,
    f: impl FnOnce(&mut Exchange, &mut Core<M>) -> Result<(), Code>,
  ) -> Result<(), Code> {
    let Some(exchange) = self.streams.get_mut(&id) else {
      return Ok(());
    };
    let result = f(exchange, &mut self.core);
    if exchange.is_done() {
      self.streams.remove(&id);
    }
    result
  }

  /// The waker of stream `id` fired.
  pub(super) fn wake(&mut self, id: StreamId, ctx: &mut Ctx<'_, '_, M>) {
    if let Err(code) = self.on_stream(id, |x, core| x.wake(core, id, ctx)) {
      self.close(code, ctx.now);
    }
  }

  /// The handler of stream `id` returned.
  pub(super) fn respond(
    &mut self,
    id: StreamId,
    response: tako_rs_core::types::Response,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    let _ = self.on_stream(id, |x, core| {
      x.respond(core, id, response, ctx);
      Ok(())
    });
  }

  fn read_uni(&mut self, id: StreamId) -> Result<(), Code> {
    let Some(uni) = self.uni.get_mut(&id) else {
      return Ok(());
    };
    let Core { quic, h3, .. } = &mut self.core;
    let mut ended = false;
    let mut stop = None;
    let mut failure = None;
    match quic.recv_stream(id).read(true) {
      Ok(mut chunks) => loop {
        match chunks.next(usize::MAX) {
          Ok(Some(chunk)) => {
            let mut input = chunk.bytes;
            loop {
              match uni.recv(h3, &mut input) {
                Ok(Some(UniEvent::Opened(UniKind::Unknown(_)))) => {
                  stop = Some(Code::H3_STREAM_CREATION_ERROR);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                  failure = Some(error);
                  break;
                }
              }
            }
            if stop.is_some() || failure.is_some() {
              break;
            }
          }
          Ok(None) | Err(quinn_proto::ReadError::Reset(_)) => {
            ended = true;
            break;
          }
          Err(quinn_proto::ReadError::Blocked) => break,
        }
      },
      Err(_) => ended = true,
    }
    match failure {
      Some(Error::Connection(code)) => return Err(code),
      Some(Error::Stream(code)) => stop = Some(code),
      Some(Error::HeadTooLarge) => stop = Some(Code::H3_EXCESSIVE_LOAD),
      None => {}
    }
    if let Some(code) = stop {
      let _ = quic.recv_stream(id).stop(varint(code));
      self.uni.remove(&id);
    } else if ended {
      let result = uni.finish(h3);
      self.uni.remove(&id);
      if let Err(Error::Connection(code)) = result {
        return Err(code);
      }
    }
    Ok(())
  }

  fn open_control(&mut self) {
    if self.control.is_some() {
      return;
    }
    let Some(id) = self.core.quic.streams().open(Dir::Uni) else {
      return;
    };
    self.control = Some(id);
    let mut out = BytesMut::new();
    self.core.h3.open_control(&mut out);
    self.control_out.push(out.freeze());
    self.flush_control();
  }

  fn flush_control(&mut self) {
    let Some(id) = self.control else {
      return;
    };
    if let Ok(written) = self
      .core
      .quic
      .send_stream(id)
      .write_chunks(&mut self.control_out)
    {
      self.control_out.drain(..written.chunks);
    }
  }

  /// Starts a graceful close: GOAWAY, after which new requests are rejected.
  pub(super) fn go_away(&mut self) {
    if self.closed {
      return;
    }
    if self.control.is_none() {
      self.close(Code::H3_NO_ERROR, Instant::now());
      return;
    }
    let mut out = BytesMut::new();
    if self.core.h3.goaway(&mut out) {
      self.control_out.push(out.freeze());
      self.flush_control();
    }
  }

  /// A handler or a response is still in progress, or response bytes are not acknowledged
  /// yet: closing drops what QUIC has not delivered.
  pub(super) fn is_busy(&mut self) -> bool {
    let control = usize::from(self.control.is_some());
    self.streams.values().any(Exchange::is_busy)
      || self.core.quic.streams().send_streams() > control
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
    for exchange in self.streams.values_mut() {
      exchange.abort();
    }
    self.streams.clear();
    self.uni.clear();
  }

  #[cfg(feature = "signals")]
  pub(super) fn signal(&mut self, opened: bool, ctx: &mut Ctx<'_, '_, M>) {
    use tako_rs_core::signals::transport as signal_tx;
    if self.opened == opened {
      return;
    }
    self.opened = opened;
    let peer = self.core.quic.remote_address().to_string();
    ctx.tasks.push(Box::pin(async move {
      if opened {
        signal_tx::emit_connection_opened(&peer, true, Some("h3")).await;
      } else {
        signal_tx::emit_connection_closed(&peer, true, Some("h3")).await;
      }
    }));
  }
}

fn info(peer: SocketAddr, sni: Option<String>) -> ConnInfo {
  ConnInfo::h3(
    peer,
    TlsInfo {
      alpn: Some(Bytes::from_static(b"h3")),
      sni: sni.map(Arc::from),
      version: Some("TLSv1.3"),
    },
  )
}
