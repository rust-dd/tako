//! Raw QUIC as an application of the driver: each connection's handler runs as a driver task
//! with a [`RawQuicSession`], over the session queues and stream pumps WebTransport uses too.

mod session;

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use quinn_proto::Dir;
use quinn_proto::Event;
use quinn_proto::StreamEvent;
use quinn_proto::StreamId;
use quinn_proto::VarInt;
pub use session::QuicError;
pub use session::RawQuicSession;
use session::Shared;

use super::App;
use super::Conn;
use super::Io;
use super::LocalTask;
use super::SendTask;
use super::Session;
use super::StreamMap;
use super::stream::Pump;
use crate::ServerConfig;

/// A `Quic` listener's handler, whose sessions are `Send` on Tokio and need not be on compio.
// `pub` in a private module: the sealed `Runtime` names it as its handler type.
#[derive(Clone)]
pub enum QuicHandler {
  #[cfg_attr(
    feature = "compio",
    allow(dead_code, reason = "Tokio listeners make it")
  )]
  Shared(Arc<dyn Fn(RawQuicSession) -> SendTask + Send + Sync>),
  #[cfg_attr(
    not(feature = "compio"),
    allow(dead_code, reason = "compio listeners make it")
  )]
  Local(Arc<dyn Fn(RawQuicSession) -> LocalTask + Send + Sync>),
}

/// The raw QUIC side of one driver.
pub(crate) struct Raw {
  handler: QuicHandler,
  /// How long a session's streams may finish after its handler returns.
  linger: Duration,
}

impl Raw {
  pub(crate) fn new(handler: QuicHandler, config: &ServerConfig) -> Self {
    Self {
      handler,
      linger: config.h3_goaway_grace.min(config.drain_timeout),
    }
  }
}

impl App for Raw {
  type Conn = RawConn;
  type Done = Infallible;

  const NAME: &'static str = "QUIC";

  /// Sessions run until the drain deadline.
  fn grace(&self) -> Duration {
    Duration::MAX
  }

  fn connect(&mut self, mut quic: quinn_proto::Connection, io: &mut Io<'_, '_>) -> RawConn {
    let queues = Session::new(&mut quic, io.ready.conn_waker(io.key));
    RawConn {
      quic,
      shared: Shared::new(queues),
      streams: StreamMap::default(),
      started: false,
      closing: None,
      closed: false,
      #[cfg(feature = "signals")]
      opened: false,
    }
  }

  fn poll_done(&mut self, _: &mut Context<'_>) -> Poll<Option<(usize, Infallible)>> {
    Poll::Ready(None)
  }
}

/// Runs a session's handler, then lets the connection close.
async fn finished(run: impl Future<Output = ()>, shared: Arc<Shared>) {
  run.await;
  shared.quic.handler_finished();
}

pub(crate) struct RawConn {
  quic: quinn_proto::Connection,
  shared: Arc<Shared>,
  streams: StreamMap<Pump>,
  /// The handler runs, or ran.
  started: bool,
  /// The handler returned; the streams may finish until then.
  closing: Option<Instant>,
  closed: bool,
  #[cfg(feature = "signals")]
  opened: bool,
}

impl RawConn {
  fn event(&mut self, event: Event, app: &Raw, io: &mut Io<'_, '_>) {
    match event {
      Event::Connected => self.start(app, io),
      Event::ConnectionLost { reason } => self.shut(QuicError::lost(reason)),
      Event::Stream(StreamEvent::Opened { dir }) => {
        while let Some(id) = self.quic.streams().accept(dir) {
          self.accept(id, io);
        }
      }
      Event::Stream(StreamEvent::Readable { id } | StreamEvent::Writable { id }) => self.pump(id),
      Event::Stream(StreamEvent::Stopped { id, error_code }) => {
        if let Some(pump) = self.streams.get_mut(&id) {
          pump.stopped(error_code);
        }
      }
      Event::DatagramReceived => {
        while let Some(datagram) = self.quic.datagrams().recv() {
          // A copy, so a queued datagram does not pin the receive buffer it came in.
          let datagram = Bytes::copy_from_slice(&datagram);
          self.shared.quic.push_datagram(datagram);
        }
      }
      Event::HandshakeDataReady
      | Event::Stream(StreamEvent::Finished { .. } | StreamEvent::Available { .. })
      | Event::DatagramsUnblocked => {}
    }
  }

  /// The handshake is done: the handler runs as a driver task, where a panic ends only its
  /// session.
  fn start(&mut self, app: &Raw, io: &mut Io<'_, '_>) {
    const WHAT: &str = "raw QUIC session handler";
    let session = RawQuicSession::new(Arc::clone(&self.shared));
    let shared = Arc::clone(&self.shared);
    let pushed = match &app.handler {
      QuicHandler::Shared(handler) => {
        let handler = Arc::clone(handler);
        let run = super::guard::run(WHAT, move || handler(session));
        io.tasks.push(Box::pin(finished(run, shared)));
        Ok(())
      }
      QuicHandler::Local(handler) => {
        let handler = Arc::clone(handler);
        let run = super::guard::run(WHAT, move || handler(session));
        io.tasks.push_local(Box::pin(finished(run, shared)))
      }
    };
    if pushed.is_err() {
      tracing::error!("a !Send raw QUIC handler needs a thread-per-core worker");
      self.shared.quic.handler_finished();
    }
    self.started = true;
    #[cfg(feature = "signals")]
    super::signal(
      io.tasks,
      &mut self.opened,
      self.quic.remote_address(),
      true,
      "quic",
    );
  }

  fn accept(&mut self, id: StreamId, io: &mut Io<'_, '_>) {
    if self.shared.quic.is_ended() {
      let _ = self.quic.recv_stream(id).stop(VarInt::from_u32(0));
      if id.dir() == Dir::Bi {
        let _ = self.quic.send_stream(id).reset(VarInt::from_u32(0));
      }
      return;
    }
    let waker = io.ready.waker(io.key, id);
    if let Some(pump) = self.shared.quic.accept(&mut self.quic, id, &[], waker) {
      self.streams.insert(id, pump);
    }
  }

  fn pump(&mut self, id: StreamId) {
    if let Some(pump) = self.streams.get_mut(&id)
      && pump.pump(&mut self.quic, id)
    {
      self.streams.remove(&id);
    }
  }

  /// Runs what the handles asked for; once the handler returned, closes the connection when its
  /// streams are delivered or its linger ends.
  fn drive(&mut self, app: &Raw, io: &mut Io<'_, '_>) {
    if self.closed {
      return;
    }
    if let Some((code, reason)) = self.shared.take_close() {
      self.close(code, reason, io.now);
      return;
    }
    let (ready, key, streams) = (io.ready, io.key, &mut self.streams);
    self.shared.quic.drive(
      &mut self.quic,
      |_| None,
      |id| ready.waker(key, id),
      |id, pump| {
        streams.insert(id, pump);
      },
    );
    if !self.started || !self.shared.quic.is_handler_done() {
      return;
    }
    if self.closing.is_none() {
      self.shared.end(QuicError::LocallyClosed);
      self.shared.quic.discard();
    }
    let until = *self.closing.get_or_insert(io.now + app.linger);
    if io.now >= until || self.quic.streams().send_streams() == 0 {
      self.close(VarInt::from_u32(0), Bytes::new(), io.now);
    }
  }

  fn close(&mut self, code: VarInt, reason: Bytes, now: Instant) {
    self.quic.close(now, code, reason);
    self.shut(QuicError::LocallyClosed);
  }

  /// The connection is gone: the session ends, and its streams and opens fail.
  fn shut(&mut self, error: QuicError) {
    self.closed = true;
    self.shared.end(error);
    self.shared.quic.lose();
    for pump in self.streams.values_mut() {
      pump.close();
    }
    self.streams.clear();
  }
}

impl Conn<Raw> for RawConn {
  fn quic(&mut self) -> &mut quinn_proto::Connection {
    &mut self.quic
  }

  fn process(&mut self, app: &mut Raw, io: &mut Io<'_, '_>) {
    while let Some(event) = self.quic.poll() {
      self.event(event, app, io);
    }
    self.drive(app, io);
  }

  /// A stream's handle moved; a wake of the session itself leaves the work to `process`.
  fn wake(&mut self, id: Option<StreamId>, _: &mut Raw, _: &mut Io<'_, '_>) {
    if let Some(id) = id {
      self.pump(id);
    }
  }

  fn done(&mut self, done: Infallible, _: &mut Raw, _: &mut Io<'_, '_>) {
    match done {}
  }

  fn deadline(&mut self) -> Option<Instant> {
    self.closing.filter(|_| !self.closed)
  }

  fn is_running(&self) -> bool {
    self.started && !self.shared.quic.is_handler_done()
  }

  fn go_away(&mut self) {}

  fn drain(&mut self, expired: bool, now: Instant) -> bool {
    if self.closed || !expired {
      return false;
    }
    let reason = Bytes::from_static(b"server shutting down");
    self.close(VarInt::from_u32(0), reason, now);
    true
  }

  fn finish(&mut self, io: &mut Io<'_, '_>) {
    #[cfg(feature = "signals")]
    super::signal(
      io.tasks,
      &mut self.opened,
      self.quic.remote_address(),
      false,
      "quic",
    );
    #[cfg(not(feature = "signals"))]
    let _ = io;
  }
}
