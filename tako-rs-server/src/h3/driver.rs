use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Instant;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use quinn_proto::ConnectionHandle;
use quinn_proto::DatagramEvent;
use quinn_proto::EndpointConfig;
use quinn_proto::Incoming;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::rt::Sleep;
use tako_rs_core::server_support::Answer;
use tako_rs_proto::h3::Code;

use super::Settings;
use super::Task;
use super::conn::Conn;
use super::conn::Ctx;
use super::conn::Scratch;
use super::handlers::Handlers;
use super::udp::Datagram;
use super::udp::Socket;
use super::udp::Udp;
use super::wake::Key;
use super::wake::Ready;
use crate::quic::ConnectionConfig;

/// Loop turns per poll before yielding, so one busy driver cannot starve its thread.
const POLL_BUDGET: usize = 16;
/// Receive batches per turn; responses to them go out before more is read.
const RECV_BATCHES: usize = 2;
/// quinn's `MAX_TRANSMIT_DATAGRAMS`: datagrams one connection sends before the next one's turn.
const TRANSMIT_BUDGET: usize = 20;

/// One UDP socket's QUIC endpoint and every connection on it, with their request handlers.
pub(super) struct Driver<M: Mode, S, St> {
  socket: S,
  udp: Udp,
  endpoint: quinn_proto::Endpoint,
  listener: Arc<ConnectionConfig>,
  settings: Settings,
  router: Arc<Router<M>>,
  /// By `ConnectionHandle`, which quinn-proto allocates densely.
  conns: Vec<Option<Conn<M>>>,
  live: usize,
  dirty: Vec<usize>,
  timers: BTreeSet<(Instant, usize)>,
  sleep: Option<Sleep>,
  armed: Option<Instant>,
  handlers: Handlers<Answer<M>>,
  tasks: FuturesUnordered<Task>,
  ready: Arc<Ready>,
  woken: Vec<Key>,
  scratch: Scratch,
  datagrams: Vec<Datagram>,
  response: Vec<u8>,
  stop: Pin<Box<St>>,
  shutdown: Option<Shutdown>,
}

struct Shutdown {
  /// Requests in flight may finish until then.
  grace: Option<Instant>,
  drain: Instant,
}

impl<M: Mode, S: Socket, St: Future<Output = ()>> Driver<M, S, St> {
  pub(super) fn new(
    socket: S,
    listener: Arc<ConnectionConfig>,
    settings: Settings,
    router: Arc<Router<M>>,
    stop: St,
  ) -> io::Result<Self> {
    let udp = Udp::new(&socket)?;
    let endpoint = quinn_proto::Endpoint::new(
      Arc::new(EndpointConfig::default()),
      Some(listener.endpoint()),
      !udp.may_fragment(),
      None,
    );
    Ok(Self {
      socket,
      udp,
      endpoint,
      listener,
      settings,
      router,
      conns: Vec::new(),
      live: 0,
      dirty: Vec::new(),
      timers: BTreeSet::new(),
      sleep: None,
      armed: None,
      handlers: Handlers::new(),
      tasks: FuturesUnordered::new(),
      ready: Arc::default(),
      woken: Vec::new(),
      scratch: Scratch::default(),
      datagrams: Vec::new(),
      response: Vec::new(),
      stop: Box::pin(stop),
      shutdown: None,
    })
  }

  pub(super) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.ready.register(cx.waker());
    self.scratch.date = None;
    if self.shutdown.is_none() && self.stop.as_mut().poll(cx).is_ready() {
      self.begin_shutdown(Instant::now());
    }
    for _ in 0..POLL_BUDGET {
      let now = Instant::now();
      let mut busy = self.receive(now, cx)?;
      busy |= self.finish_handlers(now, cx);
      while let Poll::Ready(Some(())) = self.tasks.poll_next_unpin(cx) {}
      busy |= self.wake_streams(now, cx);
      self.expire(now);
      self.drain_step(now);
      busy |= self.flush(now, cx);
      if self
        .shutdown
        .as_ref()
        .is_some_and(|s| self.live == 0 || now >= s.drain)
      {
        return Poll::Ready(Ok(()));
      }
      if !busy && !self.arm_timer(now, cx) {
        return Poll::Pending;
      }
    }
    cx.waker().wake_by_ref();
    Poll::Pending
  }

  fn receive(&mut self, now: Instant, cx: &mut Context<'_>) -> io::Result<bool> {
    let mut busy = false;
    for _ in 0..RECV_BATCHES {
      match self.udp.recv(&self.socket, cx, &mut self.datagrams) {
        Poll::Pending => break,
        Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::ConnectionReset => continue,
        Poll::Ready(Err(error)) => return Err(error),
        Poll::Ready(Ok(())) => busy = true,
      }
      let mut datagrams = std::mem::take(&mut self.datagrams);
      for datagram in datagrams.drain(..) {
        self.datagram(now, datagram, cx);
      }
      self.datagrams = datagrams;
    }
    Ok(busy)
  }

  fn datagram(&mut self, now: Instant, datagram: Datagram, cx: &mut Context<'_>) {
    self.response.clear();
    let event = self.endpoint.handle(
      now,
      datagram.from,
      datagram.to,
      datagram.ecn,
      datagram.data,
      &mut self.response,
    );
    match event {
      Some(DatagramEvent::ConnectionEvent(handle, event)) => {
        if let Some(conn) = self.conns.get_mut(handle.0).and_then(Option::as_mut) {
          conn.core.quic.handle_event(event);
          mark(&mut self.dirty, handle.0, conn);
        }
      }
      Some(DatagramEvent::NewConnection(incoming)) => self.incoming(now, incoming, cx),
      Some(DatagramEvent::Response(transmit)) => {
        self
          .udp
          .respond(&self.socket, cx, &self.response, &transmit);
      }
      None => {}
    }
  }

  fn incoming(&mut self, now: Instant, incoming: Incoming, cx: &mut Context<'_>) {
    self.response.clear();
    let full = self
      .settings
      .max_connections
      .is_some_and(|max| self.live >= max);
    if self.shutdown.is_some() || full {
      let transmit = self.endpoint.refuse(incoming, &mut self.response);
      self
        .udp
        .respond(&self.socket, cx, &self.response, &transmit);
      return;
    }
    // A retry costs the client a round-trip but proves its address, which stops UDP
    // amplification from spoofed sources.
    if self.settings.retry && !incoming.remote_address_validated() {
      if !incoming.may_retry() {
        self.endpoint.ignore(incoming);
        return;
      }
      match self.endpoint.retry(incoming, &mut self.response) {
        Ok(transmit) => {
          self
            .udp
            .respond(&self.socket, cx, &self.response, &transmit);
        }
        Err(error) => self.endpoint.ignore(error.into_incoming()),
      }
      return;
    }
    let config = Some(self.listener.for_connection());
    match self
      .endpoint
      .accept(incoming, now, &mut self.response, config)
    {
      Ok((handle, quic)) => {
        if self.conns.len() <= handle.0 {
          self.conns.resize_with(handle.0 + 1, || None);
        }
        let mut conn = Conn::new(quic, &self.router, &self.settings);
        mark(&mut self.dirty, handle.0, &mut conn);
        self.conns[handle.0] = Some(conn);
        self.live += 1;
      }
      Err(error) => {
        tracing::debug!("HTTP/3 connection refused: {}", error.cause);
        if let Some(transmit) = error.response {
          self
            .udp
            .respond(&self.socket, cx, &self.response, &transmit);
        }
      }
    }
  }

  fn finish_handlers(&mut self, now: Instant, cx: &mut Context<'_>) -> bool {
    let mut busy = false;
    while let Poll::Ready(Some((key, id, result))) = self.handlers.poll_next(cx) {
      busy = true;
      let Ok(response) = result else {
        continue;
      };
      let Self {
        conns,
        dirty,
        handlers,
        scratch,
        ready,
        tasks,
        ..
      } = self;
      if let Some(conn) = conns.get_mut(key).and_then(Option::as_mut) {
        let mut ctx = Ctx {
          key,
          now,
          cx,
          handlers,
          scratch,
          ready,
          tasks,
        };
        conn.respond(id, response, &mut ctx);
        mark(dirty, key, conn);
      }
    }
    busy
  }

  fn wake_streams(&mut self, now: Instant, cx: &mut Context<'_>) -> bool {
    self.ready.take(&mut self.woken);
    let busy = !self.woken.is_empty();
    let Self {
      conns,
      dirty,
      handlers,
      scratch,
      ready,
      tasks,
      woken,
      ..
    } = self;
    for (key, id) in woken.drain(..) {
      if let Some(conn) = conns.get_mut(key).and_then(Option::as_mut) {
        let mut ctx = Ctx {
          key,
          now,
          cx,
          handlers,
          scratch,
          ready,
          tasks,
        };
        conn.wake(id, &mut ctx);
        mark(dirty, key, conn);
      }
    }
    busy
  }

  fn expire(&mut self, now: Instant) {
    while let Some(&(at, key)) = self.timers.first()
      && at <= now
    {
      self.timers.pop_first();
      if let Some(conn) = self.conns.get_mut(key).and_then(Option::as_mut) {
        conn.timer = None;
        conn.core.quic.handle_timeout(now);
        mark(&mut self.dirty, key, conn);
      }
    }
  }

  /// Handles the events of every connection that has some, then sends what they produced.
  fn flush(&mut self, now: Instant, cx: &mut Context<'_>) -> bool {
    if !self.udp.flush(&self.socket, cx) {
      return false;
    }
    let mut busy = false;
    let mut batch = std::mem::take(&mut self.dirty);
    let Self {
      conns,
      live,
      dirty,
      handlers,
      scratch,
      ready,
      tasks,
      endpoint,
      udp,
      socket,
      timers,
      ..
    } = self;
    for (index, &key) in batch.iter().enumerate() {
      let Some(conn) = conns.get_mut(key).and_then(Option::as_mut) else {
        continue;
      };
      if udp.is_held() {
        // The socket is full: the rest stay dirty until it is writable.
        dirty.extend_from_slice(&batch[index..]);
        break;
      }
      conn.dirty = false;
      let mut ctx = Ctx {
        key,
        now,
        cx,
        handlers,
        scratch,
        ready,
        tasks,
      };
      conn.process(&mut ctx);
      let mut drained = false;
      while let Some(event) = conn.core.quic.poll_endpoint_events() {
        drained |= event.is_drained();
        if let Some(event) = endpoint.handle_event(ConnectionHandle(key), event) {
          conn.core.quic.handle_event(event);
          conn.dirty = true;
        }
      }
      let mut sent = 0;
      while sent < TRANSMIT_BUDGET && !udp.is_held() {
        udp.out.clear();
        let max = udp.max_segments();
        let Some(transmit) = conn.core.quic.poll_transmit(now, max, &mut udp.out) else {
          break;
        };
        sent += transmit
          .segment_size
          .map_or(1, |size| transmit.size.div_ceil(size));
        udp.send(socket, ctx.cx, transmit);
      }
      if sent >= TRANSMIT_BUDGET || udp.is_held() {
        conn.dirty = true;
      }
      if let Some(at) = conn.timer.take() {
        timers.remove(&(at, key));
      }
      if drained {
        #[cfg(feature = "signals")]
        conn.signal(false, &mut ctx);
        conns[key] = None;
        *live -= 1;
        continue;
      }
      conn.timer = conn.core.quic.poll_timeout();
      if let Some(at) = conn.timer {
        timers.insert((at, key));
      }
      if conn.dirty {
        dirty.push(key);
        busy = true;
      }
    }
    batch.clear();
    if dirty.is_empty() {
      *dirty = batch;
    }
    busy
  }

  fn begin_shutdown(&mut self, now: Instant) {
    tracing::debug!("Shutdown signal received, stopping HTTP/3...");
    self.shutdown = Some(Shutdown {
      grace: Some(now + self.settings.goaway_grace),
      drain: now + self.settings.drain_timeout,
    });
    for (key, conn) in self.conns.iter_mut().enumerate() {
      if let Some(conn) = conn {
        conn.go_away();
        mark(&mut self.dirty, key, conn);
      }
    }
  }

  /// While shutting down, closes connections whose requests finished, and all of them once the
  /// grace period ends.
  fn drain_step(&mut self, now: Instant) {
    let Some(shutdown) = &mut self.shutdown else {
      return;
    };
    let expired = shutdown.grace.is_some_and(|grace| now >= grace);
    if expired {
      shutdown.grace = None;
    }
    for (key, conn) in self.conns.iter_mut().enumerate() {
      if let Some(conn) = conn
        && !conn.closed
        && (expired || !conn.is_busy())
      {
        conn.close(Code::H3_NO_ERROR, now);
        mark(&mut self.dirty, key, conn);
      }
    }
  }

  /// Arms the timer for the next deadline; `true` when one is already due.
  fn arm_timer(&mut self, now: Instant, cx: &mut Context<'_>) -> bool {
    let shutdown = self
      .shutdown
      .as_ref()
      .map(|s| s.grace.unwrap_or(s.drain).min(s.drain));
    let next = self.timers.first().map(|&(at, _)| at);
    let Some(next) = next.into_iter().chain(shutdown).min() else {
      return false;
    };
    if next <= now {
      return true;
    }
    // A later deadline keeps the armed timer, which fires early and re-arms; a compio timer
    // cannot move, so resetting it costs a new one.
    if self.armed.is_none_or(|armed| next < armed || armed <= now) {
      match &mut self.sleep {
        Some(sleep) => sleep.reset(next),
        None => self.sleep = Some(tako_rs_core::rt::sleep_until(next)),
      }
      self.armed = Some(next);
    }
    let sleep = self.sleep.as_mut().expect("armed above");
    if Pin::new(sleep).poll(cx).is_ready() {
      self.armed = None;
      return true;
    }
    false
  }

  /// When shutdown must be done by, for work that follows the driver.
  pub(super) fn drain_deadline(&self) -> Option<Instant> {
    self.shutdown.as_ref().map(|s| s.drain)
  }
}

fn mark<M: Mode>(dirty: &mut Vec<usize>, key: usize, conn: &mut Conn<M>) {
  if !conn.dirty {
    conn.dirty = true;
    dirty.push(key);
  }
}
