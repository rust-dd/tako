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
use super::guard;
use super::request;
use super::wire::Idle;
use super::wire::Linger;
use super::wire::POLL_BUDGET;
use super::wire::PollDate;
use super::wire::Tick;
use super::wire::WRITE_HIGH_WATER;
use super::wire::Writer;
use crate::body::BodySender;
use crate::body::InMemory;
use crate::body::TakoBody;
use crate::types::Request;
use crate::types::Response;

mod budget;
mod handlers;

use budget::Budget;
use handlers::Handlers;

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
  /// Response bytes held for flow control, process-wide, past which a connection holding some whose
  /// peer opened no window in the last second gets `REFUSED_STREAM` for new streams.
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

const BODY: &str = "HTTP/2 response body";
/// Read buffer bytes reserved when less than 4 KiB are free; a new connection reserves them with
/// its first read.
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
  io: S,
  engine: Connection,
  start: M,
  events: Vec<Event>,
  handlers: Handlers<F>,
  uploads: StreamMap<BodySender>,
  /// Streams whose head the batch holds and whose body has not shown up in it yet.
  open: StreamSet,
  /// Bodies that came whole in the batch, by stream.
  whole: StreamMap<Bytes>,
  bodies: Vec<(u32, TakoBody)>,
  writer: Writer,
  chunks: Vec<Bytes>,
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
      io,
      engine: Connection::new(options.engine),
      start,
      events: Vec::new(),
      handlers: Handlers::new(options.engine.max_concurrent_streams as usize),
      uploads: StreamMap::default(),
      open: StreamSet::default(),
      whole: StreamMap::default(),
      bodies: Vec::new(),
      writer: Writer::default(),
      chunks: Vec::new(),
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

  /// Frees the read buffer of a connection without streams, which the next read allocates again.
  fn release_input(&mut self) {
    if self.engine.active_streams() > 0 {
      return;
    }
    let input = self.engine.input();
    if input.is_empty() && input.capacity() > 0 {
      *input = bytes::BytesMut::new();
    }
  }

  fn graceful_shutdown(self: Pin<&mut Self>) {
    self.get_mut().engine.shutdown();
  }

  fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let input = self.engine.input();
    if input.capacity() - input.len() < 4096 {
      input.reserve(INPUT);
    }
    if ready!(tokio_util::io::poll_read_buf(
      Pin::new(&mut self.io),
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
        } => match self.uploads.get(&stream_id) {
          Some(sender) => {
            sender.send(data);
            if end_stream {
              sender.finish(None);
            }
          }
          None => self.engine.release(stream_id, data.len()),
        },
        Event::Trailers { stream_id, fields } => {
          if let Some(sender) = self.uploads.get(&stream_id) {
            sender.finish(Some(request::trailers(fields)));
          }
        }
        Event::Reset { stream_id, .. } => {
          self.handlers.cancel(stream_id);
          // The connection window still holds what the body got; nothing reports it after this.
          if let Some(sender) = self.uploads.remove(&stream_id) {
            self.engine.release(stream_id, sender.take_outstanding());
          }
          self.bodies.retain(|(id, _)| *id != stream_id);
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
        self.uploads.insert(stream_id, sender);
        body
      }
    };
    let mut head = head;
    let req = request::build(&mut head, body, http::Version::HTTP_2);
    self.engine.recycle_fields(head.fields);
    let Some(req) = req else {
      self.uploads.remove(&stream_id);
      self.engine.reset(stream_id, Reason::PROTOCOL_ERROR);
      return;
    };
    let start = &mut self.start;
    if let Some(response) = self.handlers.start(stream_id, || start(req), complete) {
      self.respond(stream_id, response);
    }
  }

  /// Answers the due handlers that finish: woken ones, and those of the batch whose bodies were
  /// still on the way; `true` when any did.
  fn respond_done(&mut self) -> bool {
    let mut any = false;
    while let Some((stream_id, response)) = self.handlers.next_done() {
      any = true;
      self.respond(stream_id, response);
    }
    any
  }

  /// Returns consumed request bytes to flow control. A body nobody holds any more, neither
  /// the handler nor a response streaming from it, stops the rest of the upload.
  fn release_uploads(&mut self, cx: &Context<'_>) {
    let engine = &mut self.engine;
    self.uploads.retain(|&id, sender| {
      let consumed = sender.take_consumed(cx.waker());
      if consumed > 0 {
        engine.release(id, consumed);
      }
      if sender.is_abandoned() {
        engine.stop_receiving(id);
        return false;
      }
      true
    });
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
      Err(body) => self.bodies.push((id, body)),
    }
  }

  /// Polls response bodies whose streams have room, as far as each one is ready.
  fn poll_bodies(&mut self, cx: &mut Context<'_>) -> bool {
    let mut progress = false;
    let engine = &mut self.engine;
    let stream_buffer = self.stream_buffer;
    self.bodies.retain_mut(|(id, body)| {
      loop {
        match engine.queued(*id) {
          None => return false,
          Some(queued) if queued >= stream_buffer => return true,
          Some(_) => {}
        }
        match guard::catch(BODY, || Pin::new(&mut *body).poll_frame(cx)) {
          Ok(Poll::Ready(Some(Ok(frame)))) => {
            progress = true;
            match frame.into_data() {
              Ok(data) => {
                let end_stream = body.is_end_stream();
                if engine.send_data(*id, data, end_stream).is_err() || end_stream {
                  return false;
                }
              }
              Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                  send_trailers(engine, *id, trailers);
                }
                return false;
              }
            }
          }
          Ok(Poll::Ready(Some(Err(_)))) | Err(guard::Panicked) => {
            engine.reset(*id, Reason::INTERNAL_ERROR);
            return false;
          }
          Ok(Poll::Ready(None)) => {
            let _ = engine.send_data(*id, Bytes::new(), true);
            return false;
          }
          Ok(Poll::Pending) => return true,
        }
      }
    });
    progress
  }

  /// Writes everything the engine produced; `Ok(true)` when some bytes went out.
  fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
    let output = self.engine.output();
    if !output.is_empty() {
      output.take(&mut self.chunks);
      for chunk in self.chunks.drain(..) {
        self.writer.push(chunk);
      }
    }
    self.writer.poll_write(&mut self.io, cx)
  }

  /// Drops all a finished connection holds but its socket, which may linger for a while.
  fn shed(&mut self) {
    self.engine.shed();
    self.events = Vec::new();
    self.handlers.clear();
    self.uploads = StreamMap::default();
    self.open = StreamSet::default();
    self.whole = StreamMap::default();
    self.bodies = Vec::new();
    self.chunks = Vec::new();
  }

  fn finished(&self) -> bool {
    if !self.writer.is_idle() {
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
    for _ in 0..POLL_BUDGET {
      let mut progress = false;
      if !self.read_closed
        && !self.closing
        && self.writer.backlog() < WRITE_HIGH_WATER
        && let Poll::Ready(result) = self.poll_read(cx)
      {
        result?;
        progress = true;
      }
      if !self.closing && self.engine.process(&mut self.events).is_err() {
        self.closing = true;
        self.failed = true;
      }
      self.dispatch();
      self.release_uploads(cx);
      // A handler that woke itself while polled runs again in this poll's next turn.
      progress |= self.handlers.take_woken(cx);
      progress |= self.respond_done();
      progress |= self.poll_bodies(cx);
      if let Poll::Ready(result) = self.poll_write(cx) {
        progress |= result?;
      }
      if self.finished() {
        self.shed();
        let linger = self.linger.insert(Linger::default());
        if self.failed {
          linger.cap();
        }
        return linger.poll(&mut self.io, cx);
      }
      if !progress {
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
      return linger.poll(&mut this.io, cx);
    }
    let poll = this.poll_connection(cx);
    this.budget.charge(this.engine.held());
    poll
  }
}
