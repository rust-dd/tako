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
use futures_util::StreamExt;
use futures_util::future::AbortHandle;
use futures_util::future::Abortable;
use futures_util::future::Aborted;
use futures_util::stream::FuturesUnordered;
use http::HeaderMap;
use http::header::DATE;
use http_body::Body;
use pin_project_lite::pin_project;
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
use super::guard::internal_error;
use super::request;
use super::wire::Idle;
use super::wire::Linger;
use super::wire::POLL_BUDGET;
use super::wire::PollDate;
use super::wire::Tick;
use super::wire::WRITE_HIGH_WATER;
use super::wire::Writer;
use super::wire::poll_read;
use crate::body::BodySender;
use crate::body::InMemory;
use crate::body::TakoBody;
use crate::types::Request;
use crate::types::Response;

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
}

impl Default for H2Options {
  fn default() -> Self {
    Self {
      engine: Config::default(),
      stream_buffer: 64 << 10,
      keep_alive: None,
      idle_timeout: None,
    }
  }
}

/// Serves one HTTP/2 connection on tako's engine with `start` answering each request.
pub(super) async fn serve<S, M, F>(
  io: S,
  options: H2Options,
  stopping: Arc<ShutdownSignal>,
  start: M,
) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  let driver = Driver::new(io, options, start);
  Graceful::new(driver, Driver::graceful_shutdown, stopping).await
}

/// Where a stream's handler future lives; emptied, it serves a later stream.
type Slot<F> = Pin<Box<Option<F>>>;

/// Streams by ID, as `StreamMap` keys them.
type StreamSet = HashSet<u32, BuildHasherDefault<IdHasher>>;

/// Empty slots a connection keeps for its next streams.
const SPARE_SLOTS: usize = 32;

const HANDLER: &str = "HTTP/2 request handler";
const BODY: &str = "HTTP/2 response body";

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

/// A handler still running after its first poll.
struct Running<F>(Slot<F>);

impl<F: Future<Output = Response>> Future for Running<F> {
  type Output = Response;

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
    match self.0.as_mut().as_pin_mut() {
      Some(future) => guard::poll(HANDLER, future, cx)
        .map(|answer| answer.unwrap_or_else(|guard::Panicked| internal_error())),
      None => Poll::Pending,
    }
  }
}

pin_project! {
  /// A handler future that remembers its stream.
  struct Tagged<F> {
    id: u32,
    #[pin]
    future: Abortable<F>,
  }
}

impl<F: Future> Future for Tagged<F> {
  type Output = (u32, Result<F::Output, Aborted>);

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.project();
    let output = ready!(this.future.poll(cx));
    Poll::Ready((*this.id, output))
  }
}

struct Driver<S, M, F> {
  io: S,
  engine: Connection,
  start: M,
  events: Vec<Event>,
  /// Handlers of this batch whose request bodies may still be in it, not yet polled.
  fresh: Vec<(u32, Slot<F>)>,
  /// Handlers that did not finish on their first poll.
  handlers: FuturesUnordered<Tagged<Running<F>>>,
  spare: Vec<Slot<F>>,
  aborts: StreamMap<AbortHandle>,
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
  /// Set once every stream finished, while the connection closes without a reset.
  linger: Option<Linger>,
  date: PollDate,
  stream_buffer: usize,
  keep_alive: Option<Tick>,
  idle: Option<Idle>,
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
      fresh: Vec::new(),
      spare: Vec::new(),
      handlers: FuturesUnordered::new(),
      aborts: StreamMap::default(),
      uploads: StreamMap::default(),
      open: StreamSet::default(),
      whole: StreamMap::default(),
      bodies: Vec::new(),
      writer: Writer::default(),
      chunks: Vec::new(),
      read_closed: false,
      closing: false,
      linger: None,
      date: PollDate::default(),
      stream_buffer: options.stream_buffer,
      keep_alive: options.keep_alive.map(Tick::new),
      idle: options.idle_timeout.map(Idle::new),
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

  fn graceful_shutdown(self: Pin<&mut Self>) {
    self.get_mut().engine.shutdown();
  }

  fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    if ready!(poll_read(&mut self.io, cx, self.engine.input()))? == 0 {
      self.read_closed = true;
      self.uploads.clear();
    }
    Poll::Ready(Ok(()))
  }

  fn dispatch(&mut self, cx: &mut Context<'_>) {
    let mut events = std::mem::take(&mut self.events);
    take_whole_bodies(&mut events, &mut self.open, &mut self.whole);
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
          self.start_request(stream_id, head, end_stream, whole, cx);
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
          if let Some(handle) = self.aborts.remove(&stream_id) {
            handle.abort();
          }
          self.fresh.retain(|(id, _)| *id != stream_id);
          self.uploads.remove(&stream_id);
          self.bodies.retain(|(id, _)| *id != stream_id);
        }
        Event::GoAway { .. } => {}
      }
    }
    self.events = events;
    self.poll_fresh(cx);
  }

  /// A request whose body is complete is polled at once; one whose body is still streaming
  /// waits until the rest of the batch, which often holds that body, is dispatched.
  fn start_request(
    &mut self,
    stream_id: u32,
    head: tako_rs_proto::fields::RequestHead,
    end_stream: bool,
    whole: Option<Bytes>,
    cx: &mut Context<'_>,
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
    let mut slot = self.spare.pop().unwrap_or_else(|| Box::pin(None));
    let start = &mut self.start;
    if guard::catch(HANDLER, || slot.set(Some(start(req)))).is_err() {
      self.spare.push(slot);
      self.respond(stream_id, internal_error());
      return;
    }
    if complete {
      self.first_poll(stream_id, slot, cx);
    } else {
      self.fresh.push((stream_id, slot));
    }
  }

  /// Polls the handlers whose bodies were still on the way, now that the batch is dispatched.
  fn poll_fresh(&mut self, cx: &mut Context<'_>) {
    let mut fresh = std::mem::take(&mut self.fresh);
    for (stream_id, slot) in fresh.drain(..) {
      self.first_poll(stream_id, slot, cx);
    }
    self.fresh = fresh;
  }

  /// Most handlers finish on their first poll and leave their slot to the next stream; only
  /// one that waits joins `handlers`.
  fn first_poll(&mut self, stream_id: u32, mut slot: Slot<F>, cx: &mut Context<'_>) {
    let Some(future) = slot.as_mut().as_pin_mut() else {
      return;
    };
    if let Poll::Ready(answer) = guard::poll(HANDLER, future, cx) {
      slot.set(None);
      if self.spare.len() < SPARE_SLOTS {
        self.spare.push(slot);
      }
      self.respond(
        stream_id,
        answer.unwrap_or_else(|guard::Panicked| internal_error()),
      );
      return;
    }
    let (handle, registration) = AbortHandle::new_pair();
    self.aborts.insert(stream_id, handle);
    self.handlers.push(Tagged {
      id: stream_id,
      future: Abortable::new(Running(slot), registration),
    });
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
    let date = (!parts.headers.contains_key(DATE))
      .then(|| (&b"date"[..], self.date.get().as_bytes(), false));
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
    this.date.reset();
    this.poll_timers(cx);
    for _ in 0..POLL_BUDGET {
      let mut progress = false;
      if !this.read_closed
        && !this.closing
        && this.writer.backlog() < WRITE_HIGH_WATER
        && let Poll::Ready(result) = this.poll_read(cx)
      {
        result?;
        progress = true;
      }
      if !this.closing && this.engine.process(&mut this.events).is_err() {
        this.closing = true;
      }
      this.dispatch(cx);
      this.release_uploads(cx);
      while let Poll::Ready(Some((id, result))) = this.handlers.poll_next_unpin(cx) {
        progress = true;
        this.aborts.remove(&id);
        if let Ok(response) = result {
          this.respond(id, response);
        }
      }
      progress |= this.poll_bodies(cx);
      if let Poll::Ready(result) = this.poll_write(cx) {
        progress |= result?;
      }
      if this.finished() {
        return this.linger.insert(Linger::default()).poll(&mut this.io, cx);
      }
      if !progress {
        return Poll::Pending;
      }
    }
    cx.waker().wake_by_ref();
    Poll::Pending
  }
}
