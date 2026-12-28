use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use quinn_proto::ConnectionHandle;
use quinn_proto::DatagramEvent;
use quinn_proto::EndpointEvent;
use quinn_proto::Incoming;
use tako_rs_core::router::Locality;
use tako_rs_core::rt;
use tako_rs_core::rt::Sleep;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use super::ConnectionConfig;
use super::TaskSet;
use super::app::App;
use super::app::Conn;
use super::app::Io;
use super::flow::Quic;
use super::flow::Windows;
use super::route::Router;
use super::route::Seat;
use super::udp::Datagram;
use super::udp::Socket;
use super::udp::Udp;
use super::wake::Key;
use super::wake::Ready;

/// Loop turns per poll before yielding, so one busy driver cannot starve its thread.
const POLL_BUDGET: usize = 16;
/// Receive batches per turn; responses to them go out before more is read.
const RECV_BATCHES: usize = 2;
/// Datagrams after which the next connection may send; checked between sends, so one full GSO
/// batch is a turn.
const TRANSMIT_BUDGET: usize = 20;
/// The longest closing period while shutting down: without a round-trip time it takes 3 s, and RFC
/// 9000 10.2 lets it end early when the socket closes too.
const CLOSING: Duration = Duration::from_secs(1);

/// What shares the task's budget in a driver turn.
#[derive(Clone, Copy)]
enum Work {
  Handlers,
  Tasks,
  Streams,
}

/// The `ServerConfig` fields a driver reads.
pub(super) struct Settings {
  pub(super) grace: Duration,
  pub(super) drain_timeout: Duration,
  pub(super) retry: bool,
  pub(super) windows: Windows,
}

/// A connection with the driver's bookkeeping.
struct Slot<C> {
  conn: C,
  /// This connection's entry in the driver's timer set, at its deadline or before it.
  timer: Option<Instant>,
  dirty: bool,
  /// QUIC is done with it.
  drained: bool,
  /// While shutting down, a closed connection answers late packets until then at most.
  closing: Option<Instant>,
  /// Its share of `max_connections`.
  _place: Option<OwnedSemaphorePermit>,
}

/// One UDP socket's QUIC endpoint and every connection on it, with the application on them.
pub(super) struct Driver<A: App, S, St, L: Locality> {
  socket: S,
  udp: Udp,
  endpoint: quinn_proto::Endpoint,
  listener: Arc<ConnectionConfig>,
  settings: Settings,
  app: A,
  /// By `ConnectionHandle`, which quinn-proto allocates densely. Boxed, as a slot takes several
  /// KiB: growing would copy them all, and an ended connection would keep its part.
  conns: Vec<Option<Box<Slot<A::Conn>>>>,
  live: usize,
  dirty: Vec<usize>,
  timers: BTreeSet<(Instant, usize)>,
  sleep: Option<Sleep>,
  armed: Option<Instant>,
  tasks: TaskSet<L>,
  router: Option<Router>,
  places: Option<Arc<Semaphore>>,
  /// The order of a turn. What spent the budget goes to the end, so the rest comes first next.
  work: [Work; 3],
  ready: Arc<Ready>,
  woken: Vec<Key>,
  datagrams: Vec<Datagram>,
  response: Vec<u8>,
  stop: Pin<Box<St>>,
  shutdown: Option<Shutdown>,
}

struct Shutdown {
  /// Connections may finish their work until then.
  grace: Option<Instant>,
  drain: Instant,
}

impl<A: App, S: Socket, St: Future<Output = ()>, L: Locality> Driver<A, S, St, L> {
  pub(super) fn new(
    socket: S,
    seat: Seat,
    listener: Arc<ConnectionConfig>,
    settings: Settings,
    app: A,
    stop: St,
  ) -> io::Result<Self> {
    let udp = Udp::new(&socket)?;
    let endpoint = quinn_proto::Endpoint::new(
      seat.endpoint,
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
      app,
      conns: Vec::new(),
      live: 0,
      dirty: Vec::new(),
      timers: BTreeSet::new(),
      sleep: None,
      armed: None,
      tasks: TaskSet::new(),
      router: seat.router,
      places: seat.places,
      work: [Work::Handlers, Work::Tasks, Work::Streams],
      ready: seat.ready,
      woken: Vec::new(),
      datagrams: Vec::new(),
      response: Vec::new(),
      stop: Box::pin(stop),
      shutdown: None,
    })
  }

  pub(super) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.ready.register(cx.waker());
    self.app.begin();
    if self.shutdown.is_none() && self.stop.as_mut().poll(cx).is_ready() {
      self.begin_shutdown(Instant::now());
    }
    for _ in 0..POLL_BUDGET {
      let now = Instant::now();
      let mut busy = self.receive(now, cx)?;
      let spent = self.run(&mut busy, now, cx);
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
      if spent {
        break;
      }
      if !busy && !self.arm_timer(now, cx) {
        return Poll::Pending;
      }
    }
    cx.waker().wake_by_ref();
    Poll::Pending
  }

  /// Polls what applications and streams have to do; `true` once that spent the task's budget.
  fn run(&mut self, busy: &mut bool, now: Instant, cx: &mut Context<'_>) -> bool {
    for turn in 0..self.work.len() {
      if rt::is_spent() {
        self.work.rotate_left(turn);
        return true;
      }
      match self.work[turn] {
        Work::Handlers => *busy |= self.finish_handlers(now, cx),
        Work::Tasks => self.tasks.poll(cx),
        Work::Streams => *busy |= self.wake_streams(now, cx),
      }
    }
    rt::is_spent()
  }

  fn receive(&mut self, now: Instant, cx: &mut Context<'_>) -> io::Result<bool> {
    let mut busy = false;
    for _ in 0..RECV_BATCHES {
      match self.udp.recv(&self.socket, cx, &mut self.datagrams) {
        // `wake_streams` left some that came through another worker.
        Poll::Pending if !self.datagrams.is_empty() => {}
        Poll::Pending => break,
        Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::ConnectionReset => continue,
        Poll::Ready(Err(error)) => return Err(error),
        Poll::Ready(Ok(())) => busy = true,
      }
      let mut datagrams = std::mem::take(&mut self.datagrams);
      if let Some(router) = &mut self.router {
        datagrams.retain(|datagram| !router.hand_over(datagram));
      }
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
        if let Some(slot) = self.conns.get_mut(handle.0).and_then(Option::as_deref_mut) {
          slot.conn.quic().handle_event(event);
          mark(&mut self.dirty, handle.0, slot);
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
    let place = self.places.clone().map(Semaphore::try_acquire_owned);
    if self.shutdown.is_some() || matches!(place, Some(Err(_))) {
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
        let mut io = Io {
          key: handle.0,
          now,
          cx,
          ready: &self.ready,
          tasks: &mut self.tasks,
        };
        let quic = Quic::new(quic, self.settings.windows, now);
        let mut slot = Slot {
          conn: self.app.connect(quic, &mut io),
          timer: None,
          dirty: false,
          drained: false,
          closing: None,
          _place: place.and_then(Result::ok),
        };
        mark(&mut self.dirty, handle.0, &mut slot);
        self.conns[handle.0] = Some(Box::new(slot));
        self.live += 1;
      }
      Err(error) => {
        tracing::debug!("{} connection refused: {}", A::NAME, error.cause);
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
    while let Poll::Ready(Some((key, done))) = self.app.poll_done(cx) {
      busy = true;
      let Self {
        conns,
        dirty,
        app,
        ready,
        tasks,
        ..
      } = self;
      if let Some(slot) = conns.get_mut(key).and_then(Option::as_deref_mut) {
        let mut io = Io {
          key,
          now,
          cx,
          ready,
          tasks,
        };
        slot.conn.done(done, app, &mut io);
        mark(dirty, key, slot);
      }
    }
    busy
  }

  fn wake_streams(&mut self, now: Instant, cx: &mut Context<'_>) -> bool {
    self.ready.take(&mut self.woken, &mut self.datagrams);
    let busy = !self.woken.is_empty() || !self.datagrams.is_empty();
    let Self {
      conns,
      dirty,
      app,
      ready,
      tasks,
      woken,
      ..
    } = self;
    let mut looked_at = 0;
    for &(key, id) in &*woken {
      looked_at += 1;
      if let Some(slot) = conns.get_mut(key).and_then(Option::as_deref_mut) {
        let mut io = Io {
          key,
          now,
          cx,
          ready,
          tasks,
        };
        slot.conn.wake(id, app, &mut io);
        mark(dirty, key, slot);
      }
      if rt::is_spent() {
        break;
      }
    }
    woken.drain(..looked_at);
    busy
  }

  fn expire(&mut self, now: Instant) {
    while self.timers.first().is_some_and(|&(at, _)| at <= now)
      && let Some((at, key)) = self.next_timer()
      && at <= now
    {
      self.timers.pop_first();
      if let Some(slot) = self.conns.get_mut(key).and_then(Option::as_deref_mut) {
        slot.timer = None;
        let quic = slot.conn.quic();
        let due = quic
          .poll_timeout()
          .filter(|_| slot.closing.is_some_and(|at| at <= now));
        quic.handle_timeout(due.map_or(now, |due| due.max(now)));
        mark(&mut self.dirty, key, slot);
      }
    }
  }

  /// The first entry that is at its connection's deadline; those before it that were not move to
  /// theirs.
  fn next_timer(&mut self) -> Option<(Instant, usize)> {
    while let Some(&(at, key)) = self.timers.first() {
      let slot = self.conns.get_mut(key).and_then(Option::as_deref_mut);
      let due = slot.and_then(|slot| {
        slot.timer = deadline(slot);
        slot.timer
      });
      if due == Some(at) {
        return Some((at, key));
      }
      self.timers.pop_first();
      self.timers.extend(due.map(|due| (due, key)));
    }
    None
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
      app,
      ready,
      tasks,
      endpoint,
      udp,
      socket,
      timers,
      shutdown,
      ..
    } = self;
    for (index, &key) in batch.iter().enumerate() {
      let Some(slot) = conns.get_mut(key).and_then(Option::as_deref_mut) else {
        continue;
      };
      if udp.is_held() {
        // The socket is full: the rest stay dirty until it is writable.
        dirty.extend_from_slice(&batch[index..]);
        break;
      }
      slot.dirty = false;
      let mut io = Io {
        key,
        now,
        cx,
        ready,
        tasks,
      };
      loop {
        slot.conn.process(app, &mut io);
        if !slot.conn.quic().fit(now) {
          break;
        }
      }
      let quic = slot.conn.quic();
      while let Some(event) = quic.poll_endpoint_events() {
        // The endpoint frees the handle on this event and may give it to a new connection, so
        // it waits until the slot is gone.
        if event.is_drained() {
          slot.drained = true;
          continue;
        }
        if let Some(event) = endpoint.handle_event(ConnectionHandle(key), event) {
          quic.handle_event(event);
          slot.dirty = true;
        }
      }
      let mut sent = 0;
      while sent < TRANSMIT_BUDGET && !udp.is_held() {
        udp.out.clear();
        let max = udp.max_segments(quic.current_mtu());
        let Some(transmit) = quic.poll_transmit(now, max, &mut udp.out) else {
          break;
        };
        sent += transmit
          .segment_size
          .map_or(1, |size| transmit.size.div_ceil(size));
        udp.send(socket, io.cx, transmit);
      }
      if sent >= TRANSMIT_BUDGET || udp.is_held() {
        slot.dirty = true;
      }
      if slot.drained && !slot.conn.is_running() {
        slot.conn.finish(&mut io);
        if let Some(at) = slot.timer {
          timers.remove(&(at, key));
        }
        conns[key] = None;
        *live -= 1;
        endpoint.handle_event(ConnectionHandle(key), EndpointEvent::drained());
        continue;
      }
      // An entry before the deadline stays until it comes first: most packets move the deadline.
      if shutdown.is_some() && slot.conn.quic().is_closed() {
        slot.closing.get_or_insert(now + CLOSING);
      }
      if let Some(at) = deadline(slot)
        && slot.timer.is_none_or(|armed| at < armed)
      {
        if let Some(armed) = slot.timer.replace(at) {
          timers.remove(&(armed, key));
        }
        timers.insert((at, key));
      }
      if slot.dirty {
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
    tracing::debug!("Shutdown signal received, stopping {}...", A::NAME);
    self.shutdown = Some(Shutdown {
      grace: Some(now + self.settings.grace),
      drain: now + self.settings.drain_timeout,
    });
    for (key, slot) in self.conns.iter_mut().enumerate() {
      if let Some(slot) = slot {
        slot.conn.go_away(now);
        mark(&mut self.dirty, key, slot);
      }
    }
  }

  /// While shutting down, closes connections whose work finished, and all of them once the grace
  /// period ends.
  fn drain_step(&mut self, now: Instant) {
    let Some(shutdown) = &mut self.shutdown else {
      return;
    };
    let expired = shutdown.grace.is_some_and(|grace| now >= grace);
    if expired {
      shutdown.grace = None;
    }
    for (key, slot) in self.conns.iter_mut().enumerate() {
      if let Some(slot) = slot
        && slot.conn.drain(expired, now)
      {
        mark(&mut self.dirty, key, slot);
      }
    }
  }

  /// Arms the timer for the next deadline; `true` when one is already due.
  fn arm_timer(&mut self, now: Instant, cx: &mut Context<'_>) -> bool {
    let shutdown = self
      .shutdown
      .as_ref()
      .map(|s| s.grace.unwrap_or(s.drain).min(s.drain));
    let next = self.next_timer().map(|(at, _)| at);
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

/// When the connection of `slot` next has to act without a packet or a wake.
fn deadline<A: App, C: Conn<A>>(slot: &mut Slot<C>) -> Option<Instant> {
  let quic = slot.conn.quic().poll_timeout();
  let quic = quic.map(|at| slot.closing.map_or(at, |closing| at.min(closing)));
  quic.into_iter().chain(slot.conn.deadline()).min()
}

fn mark<C>(dirty: &mut Vec<usize>, key: usize, slot: &mut Slot<C>) {
  if !slot.dirty {
    slot.dirty = true;
    dirty.push(key);
  }
}
