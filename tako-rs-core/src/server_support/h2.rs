//! HTTP/2 on tako's own engine: one task per connection, every stream polled inside it.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::ready;
use std::time::Duration;

use bytes::Bytes;
use http::HeaderMap;
use http::header::DATE;
use http_body::Body;
use tako_rs_proto::h2::Reason;
use tako_rs_proto::h2::conn::Config;
use tako_rs_proto::h2::conn::Connection;
use tako_rs_proto::h2::conn::Event;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use super::Graceful;
use super::ShutdownSignal;
use super::buffers;
use super::request;
use super::wire::ANSWER_QUIET;
use super::wire::Idle;
use super::wire::Linger;
use super::wire::POLL_BUDGET;
use super::wire::PollDate;
use super::wire::STALLED;
use super::wire::Stall;
use super::wire::WRITE_HIGH_WATER;
use crate::body::InMemory;
use crate::body::TakoBody;
use crate::rt;
use crate::types::Request;
use crate::types::Response;

mod batch;
mod bodies;
mod budget;
mod handlers;
mod keep_alive;
mod slots;
mod socket;
mod uploads;
mod wakes;

use batch::Batch;
use bodies::Bodies;
use budget::Budget;
use handlers::Handlers;
use keep_alive::KeepAlive;
use socket::Socket;
use uploads::Uploads;
use wakes::Key;
use wakes::Wakes;

/// HTTP/2 limits of [`super::serve_connection`].
#[derive(Debug, Clone, Copy)]
pub struct H2Options {
  pub engine: Config,
  /// Response bytes a stream may have queued before its body is polled again.
  pub stream_buffer: usize,
  /// PING interval. A client that neither answers nor sends anything until the next one loses
  /// its connection; while the socket is full, it has three intervals to read some of it.
  pub keep_alive: Option<Duration>,
  /// A connection without a stream for 1 to 1.5 times this long gets a GOAWAY and closes;
  /// that includes one that never sends its preface.
  pub idle_timeout: Option<Duration>,
  /// A stream is reset when its client opens no window for the response bytes that wait for it for
  /// 1 to 1.5 times this long, and the connection closes when they wait for the socket.
  pub send_timeout: Option<Duration>,
  /// Response bytes waiting for a window or for a socket, process-wide, past which a connection
  /// whose peer let none of its own out for a second gets `REFUSED_STREAM` for new streams.
  pub max_stalled_bytes: Option<usize>,
}

impl Default for H2Options {
  fn default() -> Self {
    Self {
      engine: Config::default(),
      stream_buffer: 64 << 10,
      keep_alive: None,
      idle_timeout: None,
      send_timeout: None,
      max_stalled_bytes: Some(64 << 20),
    }
  }
}

/// Serves one HTTP/2 connection on tako's engine with `start` answering each request.
pub(super) fn serve<S, M, F>(
  io: S,
  reset_on_drop: Option<fn(&S)>,
  options: H2Options,
  stopping: Arc<ShutdownSignal>,
  start: M,
) -> impl Future<Output = io::Result<()>>
where
  S: AsyncRead + AsyncWrite + Unpin,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  let mut driver = Driver::new(io, options, start);
  driver.reset_on_drop = reset_on_drop;
  Graceful::new(driver, Driver::graceful_shutdown, stopping)
}

/// Read buffer bytes reserved when less than 4 KiB are free while streams are open.
const INPUT: usize = 16 << 10;

struct Driver<S, M, F> {
  socket: Socket<S>,
  /// Lets the drop of the socket reset the connection, so the kernel frees what it has unsent.
  reset_on_drop: Option<fn(&S)>,
  engine: Connection,
  start: M,
  wakes: Wakes,
  handlers: Handlers<F>,
  uploads: Uploads,
  bodies: Bodies,
  read_closed: bool,
  /// The engine failed on a protocol error.
  failed: bool,
  /// How long a client without streams may leave the GOAWAY of a shutdown unanswered.
  answer: Option<rt::Sleep>,
  /// Set once every stream finished, while the connection closes without a reset.
  linger: Option<Linger>,
  date: PollDate,
  stream_buffer: usize,
  keep_alive: Option<KeepAlive>,
  idle: Option<Idle>,
  stall: Stall,
  budget: Budget,
}

impl<S, M, F> Driver<S, M, F>
where
  S: AsyncRead + AsyncWrite + Unpin,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  fn new(io: S, options: H2Options, start: M) -> Self {
    Self {
      socket: Socket::new(io),
      reset_on_drop: None,
      engine: Connection::new(options.engine),
      start,
      wakes: Wakes::default(),
      handlers: Handlers::new(),
      uploads: Uploads::default(),
      bodies: Bodies::default(),
      read_closed: false,
      failed: false,
      answer: None,
      linger: None,
      date: PollDate::default(),
      stream_buffer: options.stream_buffer,
      keep_alive: options.keep_alive.map(KeepAlive::new),
      idle: options.idle_timeout.map(Idle::new),
      stall: Stall::new(options.send_timeout),
      budget: Budget::new(options.max_stalled_bytes),
    }
  }

  fn poll_timers(&mut self, cx: &mut Context<'_>) {
    if let Some(keep_alive) = &mut self.keep_alive {
      keep_alive.poll(&mut self.engine, cx);
    }
    let active = self.engine.active_streams() > 0 || !self.handlers.is_empty();
    if let Some(idle) = &mut self.idle {
      if idle.expired(cx, active) {
        self.engine.shutdown();
      } else if idle.is_quiet() && !active {
        self.handlers = Handlers::new();
        self.bodies = Bodies::default();
      }
    }
  }

  /// Gives back what only streams need: the next ones take it from the thread again.
  fn rest(&mut self) {
    self.handlers.trim();
    self.bodies.trim();
    if self.engine.active_streams() > 0 {
      return;
    }
    self.engine.rest();
    let input = self.engine.input();
    if input.is_empty() && input.capacity() > 0 {
      buffers::give_back(input);
    }
  }

  fn graceful_shutdown(self: Pin<&mut Self>) {
    self.get_mut().engine.shutdown();
  }

  fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let idle = self.engine.active_streams() == 0;
    let input = self.engine.input();
    if idle && input.capacity() == 0 {
      *input = buffers::take();
    } else if input.capacity() - input.len() < 4096 {
      input.reserve(INPUT);
    }
    if ready!(tokio_util::io::poll_read_buf(
      Pin::new(&mut self.socket.io),
      cx,
      input
    ))?
      == 0
    {
      self.read_closed = true;
      self.uploads.clear();
    } else {
      self.heard();
    }
    Poll::Ready(Ok(()))
  }

  fn heard(&mut self) {
    if let Some(keep_alive) = &mut self.keep_alive {
      keep_alive.heard();
    }
  }

  fn dispatch(&mut self, batch: &mut Batch) {
    batch.find_whole_bodies();
    let mut refused = false;
    for event in batch.events.drain(..) {
      match event {
        Event::Request {
          stream_id,
          head,
          end_stream,
        } => {
          if let Some(idle) = &mut self.idle {
            idle.touch();
          }
          let whole = batch.whole.remove(&stream_id);
          if self.budget.refuses(&self.engine) {
            refused = true;
            self.refuse(stream_id, whole);
            continue;
          }
          self.start_request(stream_id, head, end_stream, whole);
        }
        Event::Data {
          stream_id,
          data,
          end_stream,
        } => match self.uploads.get(stream_id) {
          Some(sender) => {
            sender.send(data);
            if end_stream {
              sender.finish(None);
            }
          }
          None => self.engine.release(stream_id, data.len()),
        },
        Event::Trailers { stream_id, fields } => {
          if let Some(sender) = self.uploads.get(stream_id) {
            sender.finish(Some(fields));
          }
        }
        Event::Reset { stream_id, .. } => self.forget(stream_id),
        Event::GoAway { .. } => {}
      }
    }
    // A refused burst keeps none of the room it took, so stalled peers stay cheap.
    if refused {
      self.engine.shrink_to_fit();
    }
    self.respond_done();
  }

  /// Drops what a stream that was reset leaves behind.
  fn forget(&mut self, stream_id: u32) {
    self.handlers.cancel(stream_id);
    // The connection window still holds what the body got; nothing reports it after this.
    if let Some(sender) = self.uploads.remove(stream_id) {
      self.engine.release(stream_id, sender.take_outstanding());
    }
    self.bodies.cancel(stream_id);
  }

  /// Turns a stream away before its handler runs; its header map is dropped, not kept for reuse.
  fn refuse(&mut self, stream_id: u32, whole: Option<Bytes>) {
    if let Some(data) = whole {
      self.engine.release(stream_id, data.len());
    }
    self.engine.reset(stream_id, Reason::REFUSED_STREAM);
  }

  /// A request whose body is complete is polled at once; one whose body is still streaming
  /// waits until the rest of the batch, which often holds that body, is dispatched.
  fn start_request(
    &mut self,
    stream_id: u32,
    head: tako_rs_proto::fields::RequestHead,
    end_stream: bool,
    whole: Option<Bytes>,
  ) {
    let complete = end_stream || whole.is_some();
    let body = match whole {
      _ if end_stream => TakoBody::empty(),
      Some(data) => {
        self.engine.release(stream_id, data.len());
        TakoBody::from(data)
      }
      None => {
        let (sender, body) = TakoBody::channel();
        self.uploads.insert(&self.wakes, stream_id, sender);
        body
      }
    };
    let req = request::build(head, body, http::Version::HTTP_2);
    let start = &mut self.start;
    if let Some(response) = self
      .handlers
      .start(&self.wakes, stream_id, || start(req), complete)
    {
      self.respond(stream_id, response);
    }
  }

  /// Answers the due handlers that finish: woken ones, and those of the batch whose bodies were
  /// still on the way.
  fn respond_done(&mut self) {
    while let Some((stream_id, response)) = self.handlers.next_done() {
      self.respond(stream_id, response);
    }
  }

  /// Hands every key woken since the last call to what it stands for.
  fn take_woken(&mut self) {
    let keys = self.wakes.take();
    for &key in &keys {
      match key {
        Key::Handler(slot) => self.handlers.woken(slot),
        Key::Body(slot) => self.bodies.woken(slot),
        Key::Upload(stream_id) => self.uploads.woken(stream_id, &mut self.engine),
      }
    }
    self.wakes.recycle(keys);
  }

  /// Whether anything holds a waker of this connection.
  fn is_waiting(&self) -> bool {
    !self.handlers.is_empty() || !self.bodies.is_empty() || !self.uploads.is_empty()
  }

  fn respond(&mut self, id: u32, response: Response) {
    let (parts, body) = response.into_parts();
    let end_stream = body.is_end_stream();
    let date =
      (!parts.headers.contains_key(DATE)).then(|| (&b"date"[..], &self.date.get()[..], false));
    let sent = self.engine.send_headers(
      id,
      parts.status.as_u16(),
      date.into_iter().chain(fields(&parts.headers)),
      end_stream,
    );
    // Once encoded, the map serves a later request or response on this thread.
    crate::recycle::recycle_headers(parts.headers);
    if sent.is_err() || end_stream {
      return;
    }
    let body = match body.into_owned() {
      Ok(data) => {
        let _ = self.engine.send_data_owned(id, data, true);
        return;
      }
      Err(body) => body,
    };
    match body.into_in_memory() {
      Ok(InMemory::Data(data)) => {
        let _ = self.engine.send_data(id, data, true);
      }
      Ok(InMemory::Trailed(data, trailers)) => {
        let last = trailers.is_none();
        if let Some(data) = data
          && (self.engine.send_data(id, data, last).is_err() || last)
        {
          return;
        }
        if let Some(trailers) = trailers {
          send_trailers(&mut self.engine, id, trailers);
        }
      }
      Err(body) => self.bodies.push(&self.wakes, id, body),
    }
  }

  /// Cuts off the responses that the client left untouched for too long; `false` when that is the
  /// whole connection.
  fn cut_stalled(&mut self, cx: &Context<'_>) -> bool {
    let socket_full = self.engine.backlog() > 0;
    if !socket_full && self.engine.held() == 0 {
      self.stall.rest(cx);
      return true;
    }
    if !self.stall.ticked(cx) {
      return true;
    }
    if socket_full {
      return !self.stall.is_over();
    }
    self.stall.moved();
    for id in self.engine.stalled(STALLED) {
      self.engine.reset(id, Reason::CANCEL);
      self.forget(id);
      // Only the next poll writes the reset.
      cx.waker().wake_by_ref();
    }
    true
  }

  /// Drops all a finished connection holds but its socket, which may linger for a while.
  fn shed(&mut self) {
    buffers::give_back(self.engine.input());
    self.engine.shed();
    self.handlers = Handlers::new();
    self.uploads.clear();
    self.bodies = Bodies::default();
  }

  /// Whether every stream is over.
  fn is_done(&self) -> bool {
    self.engine.active_streams() == 0 && self.handlers.is_empty() && self.bodies.is_empty()
  }

  fn finished(&self) -> bool {
    if self.engine.backlog() > 0 || !self.socket.is_flushed() {
      return false;
    }
    // A client that closed can neither finish a request body nor open a flow-control window,
    // so its streams end with it, as they do in h2.
    self.failed || self.read_closed || (self.engine.is_going_away() && self.is_done())
  }

  /// Whether a client that has nothing else to do still did not answer a shutdown in time.
  fn is_unanswered(&mut self, cx: &mut Context<'_>) -> bool {
    self.engine.is_leaving()
      && self.is_done()
      && self
        .answer
        .get_or_insert_with(|| rt::sleep_until(rt::now() + ANSWER_QUIET))
        .poll_deadline(cx)
        .is_ready()
  }

  fn poll_connection(&mut self, batch: &mut Batch, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.date.reset();
    let mut held_back = self.engine.backlog() > 0;
    self.poll_timers(cx);
    if self.is_waiting() {
      self.wakes.begin(cx);
    }
    let buffer = self.budget.response_buffer();
    let bodies_first = std::mem::take(&mut self.bodies.first);
    if bodies_first {
      self
        .bodies
        .poll(&mut self.engine, self.stream_buffer, buffer);
    }
    for _ in 0..POLL_BUDGET {
      let mut again = false;
      let reading = !self.read_closed && !self.failed;
      let full = reading && self.engine.backlog() >= WRITE_HIGH_WATER;
      if reading
        && !full
        && let Poll::Ready(result) = self.poll_read(cx)
      {
        result?;
        again = true;
      }
      if !self.failed && self.engine.process(&mut batch.events).is_err() {
        self.failed = true;
      }
      self.dispatch(batch);
      if self.is_waiting() {
        self.wakes.begin(cx);
      }
      if self.wakes.is_polling() {
        self.take_woken();
        self.respond_done();
        self
          .bodies
          .poll(&mut self.engine, self.stream_buffer, buffer);
        // What handlers and bodies just read opens the client's window in the same write.
        self.take_woken();
        again |= self.handlers.has_due();
      }
      let spent = self.is_waiting() && rt::is_spent();
      if self.socket.write(self.engine.output(), spent, cx)? {
        self.budget.wrote();
        self.stall.moved();
        // The socket was full, so it has room only because the client took bytes.
        if std::mem::take(&mut held_back) {
          self.heard();
          if let Some(idle) = &mut self.idle {
            idle.touch();
          }
        }
      }
      if self.is_unanswered(cx) {
        self.engine.finish_shutdown();
        continue;
      }
      if self.finished() {
        self.shed();
        let linger = self.linger.insert(Linger::default());
        if self.failed {
          linger.cap();
        }
        return linger.poll(&mut self.socket.io, cx);
      }
      let backlog = self.engine.backlog();
      let lost = |keep_alive: &KeepAlive| keep_alive.is_lost(backlog > 0);
      if self.keep_alive.as_ref().is_some_and(lost) {
        return Poll::Ready(Err(io::Error::new(
          io::ErrorKind::TimedOut,
          "the client left a PING unanswered",
        )));
      }
      // Nothing else brings back bodies or reads that waited for the socket.
      again |= self.bodies.has_due() && backlog < buffer || full && backlog < WRITE_HIGH_WATER;
      if !again && self.wakes.rest() {
        if !self.cut_stalled(cx) {
          if let Some(reset) = self.reset_on_drop {
            reset(&self.socket.io);
          }
          return Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client left a response unread",
          )));
        }
        self.rest();
        return Poll::Pending;
      }
      if spent {
        self.bodies.first = !bodies_first && self.bodies.has_due();
        break;
      }
    }
    cx.waker().wake_by_ref();
    Poll::Pending
  }
}

/// A header map's fields as the engine encodes them.
fn fields(map: &HeaderMap) -> impl Iterator<Item = (&[u8], &[u8], bool)> {
  map.iter().map(|(name, value)| {
    (
      name.as_str().as_bytes(),
      value.as_bytes(),
      value.is_sensitive(),
    )
  })
}

fn send_trailers(engine: &mut Connection, id: u32, trailers: HeaderMap) {
  let _ = engine.send_trailers(id, fields(&trailers));
  crate::recycle::recycle_headers(trailers);
}

impl<S, M, F> Future for Driver<S, M, F>
where
  S: AsyncRead + AsyncWrite + Unpin,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  type Output = io::Result<()>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.get_mut();
    if let Some(linger) = &mut this.linger {
      return linger.poll(&mut this.socket.io, cx);
    }
    if this.engine.backlog() == 0 {
      *this.engine.output() = socket::take_output();
    }
    let poll = Batch::with(|batch| this.poll_connection(batch, cx));
    this.wakes.leave(cx);
    if this.engine.backlog() == 0 {
      socket::give_back_output(std::mem::take(this.engine.output()));
    }
    this.budget.charge(&this.engine);
    poll
  }
}
