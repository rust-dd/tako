//! HTTP/2 on tako's own engine: one task per connection, every stream polled inside it.

use std::collections::HashSet;
use std::future::Future;
use std::hash::BuildHasherDefault;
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
use tako_rs_proto::h2::conn::IdHasher;
use tako_rs_proto::h2::conn::StreamMap;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use super::Graceful;
use super::ShutdownSignal;
use super::buffers;
use super::request;
use super::wire::Idle;
use super::wire::Linger;
use super::wire::POLL_BUDGET;
use super::wire::PollDate;
use super::wire::Tick;
use super::wire::WRITE_HIGH_WATER;
use crate::body::InMemory;
use crate::body::TakoBody;
use crate::types::Request;
use crate::types::Response;

mod bodies;
mod budget;
mod handlers;
mod socket;
mod uploads;
mod wakes;

use bodies::Bodies;
use budget::Budget;
use handlers::Handlers;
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
  /// PING interval; a PING still unanswered at the next one closes the connection.
  pub keep_alive: Option<Duration>,
  /// A connection without a stream for 1 to 1.5 times this long gets a GOAWAY and closes;
  /// that includes one that never sends its preface.
  pub idle_timeout: Option<Duration>,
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
      max_stalled_bytes: Some(64 << 20),
    }
  }
}

/// Serves one HTTP/2 connection on tako's engine with `start` answering each request.
pub(super) fn serve<S, M, F>(
  io: S,
  options: H2Options,
  stopping: Arc<ShutdownSignal>,
  start: M,
) -> impl Future<Output = io::Result<()>>
where
  S: AsyncRead + AsyncWrite + Unpin,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  let driver = Driver::new(io, options, start);
  Graceful::new(driver, Driver::graceful_shutdown, stopping)
}

/// Streams by ID, as `StreamMap` keys them.
type StreamSet = HashSet<u32, BuildHasherDefault<IdHasher>>;

/// Read buffer bytes reserved when less than 4 KiB are free while streams are open.
const INPUT: usize = 16 << 10;

/// Moves out of `events` each request body that came whole, in one DATA frame, in the same
/// batch as its head; that frame is left empty.
fn take_whole_bodies(events: &mut [Event], open: &mut StreamSet, whole: &mut StreamMap<Bytes>) {
  for event in events {
    match event {
      Event::Request {
        stream_id,
        end_stream: false,
        ..
      } => {
        open.insert(*stream_id);
      }
      Event::Data {
        stream_id,
        data,
        end_stream,
      } => {
        if open.remove(stream_id) && *end_stream {
          whole.insert(*stream_id, std::mem::take(data));
        }
      }
      Event::Trailers { stream_id, .. } | Event::Reset { stream_id, .. } => {
        open.remove(stream_id);
      }
      Event::Request { .. } | Event::GoAway { .. } => {}
    }
  }
  open.clear();
}

struct Driver<S, M, F> {
  socket: Socket<S>,
  engine: Connection,
  start: M,
  events: Vec<Event>,
  wakes: Wakes,
  handlers: Handlers<F>,
  uploads: Uploads,
  /// Streams whose head the batch holds and whose body has not shown up in it yet.
  open: StreamSet,
  /// Bodies that came whole in the batch, by stream.
  whole: StreamMap<Bytes>,
  bodies: Bodies,
  read_closed: bool,
  closing: bool,
  /// The engine failed on a protocol error.
  failed: bool,
  /// Set once every stream finished, while the connection closes without a reset.
  linger: Option<Linger>,
  date: PollDate,
  stream_buffer: usize,
  keep_alive: Option<Tick>,
  idle: Option<Idle>,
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
      engine: Connection::new(options.engine),
      start,
      events: Vec::new(),
      wakes: Wakes::default(),
      handlers: Handlers::new(options.engine.max_concurrent_streams as usize),
      uploads: Uploads::default(),
      open: StreamSet::default(),
      whole: StreamMap::default(),
      bodies: Bodies::default(),
      read_closed: false,
      closing: false,
      failed: false,
      linger: None,
      date: PollDate::default(),
      stream_buffer: options.stream_buffer,
      keep_alive: options.keep_alive.map(Tick::new),
      idle: options.idle_timeout.map(Idle::new),
      budget: Budget::new(options.max_stalled_bytes),
    }
  }

  fn poll_timers(&mut self, cx: &mut Context<'_>) {
    if let Some(tick) = &mut self.keep_alive {
      while tick.fired(cx) {
        if self.engine.ping_outstanding() {
          self.closing = true;
          return;
        }
        self.engine.ping();
      }
    }
    let active = self.engine.active_streams() > 0 || !self.handlers.is_empty();
    if let Some(idle) = &mut self.idle
      && idle.expired(cx, active)
    {
      self.engine.shutdown();
      self.closing = true;
    }
  }

  /// Gives back the read buffer of a connection without streams; the next read takes one again.
  fn release_input(&mut self) {
    if self.engine.active_streams() > 0 {
      return;
    }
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
    }
    Poll::Ready(Ok(()))
  }

  fn dispatch(&mut self) {
    let mut events = std::mem::take(&mut self.events);
    take_whole_bodies(&mut events, &mut self.open, &mut self.whole);
    let mut refused = false;
    for event in events.drain(..) {
      match event {
        Event::Request {
          stream_id,
          head,
          end_stream,
        } => {
          if let Some(idle) = &mut self.idle {
            idle.touch();
          }
          let whole = self.whole.remove(&stream_id);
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
            sender.finish(Some(request::trailers(fields)));
          }
        }
        Event::Reset { stream_id, .. } => {
          self.handlers.cancel(stream_id);
          // The connection window still holds what the body got; nothing reports it after this.
          if let Some(sender) = self.uploads.remove(stream_id) {
            self.engine.release(stream_id, sender.take_outstanding());
          }
          self.bodies.cancel(stream_id);
        }
        Event::GoAway { .. } => {}
      }
    }
    // A refused burst keeps none of the room it took, so stalled peers stay cheap.
    if refused {
      events.shrink_to_fit();
      self.engine.shrink_to_fit();
    }
    self.events = events;
    self.respond_done();
  }

  /// Turns a stream away before its handler runs; its field list is dropped, not kept for reuse.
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
    let mut head = head;
    let req = request::build(&mut head, body, http::Version::HTTP_2);
    self.engine.recycle_fields(head.fields);
    let Some(req) = req else {
      self.uploads.remove(stream_id);
      self.engine.reset(stream_id, Reason::PROTOCOL_ERROR);
      return;
    };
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

  /// Drops all a finished connection holds but its socket, which may linger for a while.
  fn shed(&mut self) {
    buffers::give_back(self.engine.input());
    self.engine.shed();
    self.events = Vec::new();
    self.handlers.clear();
    self.uploads.clear();
    self.open = StreamSet::default();
    self.whole = StreamMap::default();
    self.bodies = Bodies::default();
  }

  fn finished(&self) -> bool {
    if self.engine.backlog() > 0 || !self.socket.is_flushed() {
      return false;
    }
    // A client that closed can neither finish a request body nor open a flow-control window,
    // so its streams end with it, as they do in h2.
    self.closing
      || self.read_closed
      || (self.engine.is_going_away()
        && self.engine.active_streams() == 0
        && self.handlers.is_empty()
        && self.bodies.is_empty())
  }

  fn poll_connection(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.date.reset();
    self.poll_timers(cx);
    if self.is_waiting() {
      self.wakes.begin(cx);
    }
    let buffer = self.budget.response_buffer();
    for _ in 0..POLL_BUDGET {
      let mut again = false;
      let reading = !self.read_closed && !self.closing;
      let full = reading && self.engine.backlog() >= WRITE_HIGH_WATER;
      if reading
        && !full
        && let Poll::Ready(result) = self.poll_read(cx)
      {
        result?;
        again = true;
      }
      if !self.closing && self.engine.process(&mut self.events).is_err() {
        self.closing = true;
        self.failed = true;
      }
      self.dispatch();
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
      if self.socket.write(self.engine.output(), cx)? {
        self.budget.wrote();
      }
      if self.finished() {
        self.shed();
        let linger = self.linger.insert(Linger::default());
        if self.failed {
          linger.cap();
        }
        return linger.poll(&mut self.socket.io, cx);
      }
      // Nothing else brings back bodies or reads that waited for the socket.
      let backlog = self.engine.backlog();
      again |= self.bodies.has_due() && backlog < buffer || full && backlog < WRITE_HIGH_WATER;
      if !again && self.wakes.rest() {
        self.release_input();
        return Poll::Pending;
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
    let poll = this.poll_connection(cx);
    this.wakes.leave(cx);
    if this.engine.backlog() == 0 {
      socket::give_back_output(std::mem::take(this.engine.output()));
    }
    this.budget.charge(&this.engine);
    poll
  }
}
