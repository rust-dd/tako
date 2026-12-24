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
use futures_util::StreamExt;
use futures_util::future::AbortHandle;
use futures_util::future::Abortable;
use futures_util::future::Aborted;
use futures_util::stream::FuturesUnordered;
use http::header::DATE;
use http_body::Body;
use pin_project_lite::pin_project;
use tako_rs_proto::h2::Reason;
use tako_rs_proto::h2::conn::Config;
use tako_rs_proto::h2::conn::Connection;
use tako_rs_proto::h2::conn::Event;
use tako_rs_proto::h2::conn::StreamMap;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use super::Graceful;
use super::ShutdownSignal;
use super::connection_router;
use super::respond;
use super::wire::Idle;
use super::wire::POLL_BUDGET;
use super::wire::PollDate;
use super::wire::Tick;
use super::wire::WRITE_HIGH_WATER;
use super::wire::Writer;
use super::wire::poll_read;
use crate::body::BodySender;
use crate::body::TakoBody;
use crate::conn_info::ConnInfo;
use crate::router::Router;
use crate::types::Request;
use crate::types::Response;

mod request;

/// Limits for [`serve_h2`].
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

/// Serves one HTTP/2 connection on tako's engine until it closes or `stopping` drains it.
///
/// # Errors
///
/// The socket's I/O error, if reading or writing failed.
pub async fn serve_h2<S>(
  io: S,
  router: &Arc<Router>,
  info: ConnInfo,
  options: H2Options,
  stopping: Arc<ShutdownSignal>,
) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin,
{
  serve_h2_with(io, router, info, options, stopping, tokio::time::sleep).await
}

/// [`serve_h2`] on another runtime: `sleep` is its timer, used between keep-alive PINGs.
///
/// # Errors
///
/// The socket's I/O error, if reading or writing failed.
pub async fn serve_h2_with<S, T, Z>(
  io: S,
  router: &Arc<Router>,
  info: ConnInfo,
  options: H2Options,
  stopping: Arc<ShutdownSignal>,
  sleep: T,
) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin,
  T: Fn(Duration) -> Z + Unpin,
  Z: Future<Output = ()>,
{
  let router = connection_router(router);
  let start = move |req| respond(Arc::clone(&router), req, &info);
  serve_h2_fn(io, options, stopping, sleep, start).await
}

/// [`serve_h2_with`] where `start` answers each request instead of a router.
///
/// # Errors
///
/// The socket's I/O error, if reading or writing failed.
pub async fn serve_h2_fn<S, M, F, T, Z>(
  io: S,
  options: H2Options,
  stopping: Arc<ShutdownSignal>,
  sleep: T,
  start: M,
) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
  T: Fn(Duration) -> Z + Unpin,
  Z: Future<Output = ()>,
{
  let driver = Driver::new(io, options, sleep, start);
  Graceful::new(driver, Driver::graceful_shutdown, stopping).await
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

struct Driver<S, M, F, T, Z> {
  io: S,
  engine: Connection,
  start: M,
  events: Vec<Event>,
  /// Handlers of this batch whose request bodies may still be in it, not yet polled.
  fresh: Vec<(u32, Pin<Box<F>>)>,
  /// Handlers that did not finish on their first poll.
  handlers: FuturesUnordered<Tagged<Pin<Box<F>>>>,
  aborts: StreamMap<AbortHandle>,
  uploads: StreamMap<BodySender>,
  bodies: Vec<(u32, TakoBody)>,
  writer: Writer,
  chunks: Vec<Bytes>,
  read_closed: bool,
  closing: bool,
  date: PollDate,
  stream_buffer: usize,
  sleep: T,
  keep_alive: Option<Tick<Z>>,
  idle: Option<Idle<Z>>,
}

impl<S, M, F, T, Z> Driver<S, M, F, T, Z>
where
  S: AsyncRead + AsyncWrite + Unpin,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
  T: Fn(Duration) -> Z + Unpin,
  Z: Future<Output = ()>,
{
  fn new(io: S, options: H2Options, sleep: T, start: M) -> Self {
    Self {
      io,
      engine: Connection::new(options.engine),
      start,
      events: Vec::new(),
      fresh: Vec::new(),
      handlers: FuturesUnordered::new(),
      aborts: StreamMap::default(),
      uploads: StreamMap::default(),
      bodies: Vec::new(),
      writer: Writer::default(),
      chunks: Vec::new(),
      read_closed: false,
      closing: false,
      date: PollDate::default(),
      stream_buffer: options.stream_buffer,
      keep_alive: options.keep_alive.map(|period| Tick::new(period, &sleep)),
      idle: options
        .idle_timeout
        .map(|timeout| Idle::new(timeout, &sleep)),
      sleep,
    }
  }

  fn poll_timers(&mut self, cx: &mut Context<'_>) {
    if let Some(tick) = &mut self.keep_alive {
      while tick.fired(cx, &self.sleep) {
        if self.engine.ping_outstanding() {
          self.closing = true;
          return;
        }
        self.engine.ping();
      }
    }
    let active = self.engine.active_streams() > 0 || !self.handlers.is_empty();
    if let Some(idle) = &mut self.idle
      && idle.expired(cx, &self.sleep, active)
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
          self.start_request(stream_id, head, end_stream, cx);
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

  /// A request without a body is polled at once; one with a body waits until the rest of the
  /// batch, which often holds that body, is dispatched.
  fn start_request(
    &mut self,
    stream_id: u32,
    head: tako_rs_proto::h2::conn::RequestHead,
    end_stream: bool,
    cx: &mut Context<'_>,
  ) {
    let body = if end_stream {
      TakoBody::empty()
    } else {
      let (sender, body) = TakoBody::channel();
      self.uploads.insert(stream_id, sender);
      body
    };
    let mut head = head;
    let req = request::build(&mut head, body);
    self.engine.recycle_fields(head.fields);
    let Some(req) = req else {
      self.uploads.remove(&stream_id);
      self.engine.reset(stream_id, Reason::PROTOCOL_ERROR);
      return;
    };
    let future = Box::pin((self.start)(req));
    if end_stream {
      self.first_poll(stream_id, future, cx);
    } else {
      self.fresh.push((stream_id, future));
    }
  }

  /// Polls the handlers whose bodies were still on the way, now that the batch is dispatched.
  fn poll_fresh(&mut self, cx: &mut Context<'_>) {
    let mut fresh = std::mem::take(&mut self.fresh);
    for (stream_id, future) in fresh.drain(..) {
      self.first_poll(stream_id, future, cx);
    }
    self.fresh = fresh;
  }

  /// Most handlers finish on their first poll; only one that waits joins `handlers`.
  fn first_poll(&mut self, stream_id: u32, mut future: Pin<Box<F>>, cx: &mut Context<'_>) {
    if let Poll::Ready(response) = future.as_mut().poll(cx) {
      self.respond(stream_id, response);
      return;
    }
    let (handle, registration) = AbortHandle::new_pair();
    self.aborts.insert(stream_id, handle);
    self.handlers.push(Tagged {
      id: stream_id,
      future: Abortable::new(future, registration),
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
    let date = (!parts.headers.contains_key(DATE)).then(|| self.date.get().clone());
    let date = date
      .as_ref()
      .map(|date| (&b"date"[..], date.as_bytes(), false));
    let fields = parts.headers.iter().map(|(name, value)| {
      (
        name.as_str().as_bytes(),
        value.as_bytes(),
        value.is_sensitive(),
      )
    });
    let sent = self.engine.send_headers(
      id,
      parts.status.as_u16(),
      date.into_iter().chain(fields),
      end_stream,
    );
    // Once encoded, the map serves a later request or response on this thread.
    crate::recycle::recycle_headers(parts.headers);
    if sent.is_ok() && !end_stream {
      self.bodies.push((id, body));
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
        match Pin::new(&mut *body).poll_frame(cx) {
          Poll::Ready(Some(Ok(frame))) => {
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
                  let _ = engine.send_trailers(*id, request::trailer_fields(&trailers));
                }
                return false;
              }
            }
          }
          Poll::Ready(Some(Err(_))) => {
            engine.reset(*id, Reason::INTERNAL_ERROR);
            return false;
          }
          Poll::Ready(None) => {
            let _ = engine.send_data(*id, Bytes::new(), true);
            return false;
          }
          Poll::Pending => return true,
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
    self.closing
      || ((self.read_closed || self.engine.is_going_away())
        && self.engine.active_streams() == 0
        && self.handlers.is_empty()
        && self.bodies.is_empty())
  }
}

impl<S, M, F, T, Z> Future for Driver<S, M, F, T, Z>
where
  S: AsyncRead + AsyncWrite + Unpin,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
  T: Fn(Duration) -> Z + Unpin,
  Z: Future<Output = ()>,
{
  type Output = io::Result<()>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.get_mut();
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
        return Poll::Ready(Ok(()));
      }
      if !progress {
        return Poll::Pending;
      }
    }
    cx.waker().wake_by_ref();
    Poll::Pending
  }
}
