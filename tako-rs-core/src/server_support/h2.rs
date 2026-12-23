//! HTTP/2 on tako's own engine: one task per connection, every stream polled inside it.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::ready;
use std::time::Duration;

use bytes::Buf;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::future::AbortHandle;
use futures_util::future::Abortable;
use futures_util::future::Aborted;
use futures_util::stream::FuturesUnordered;
use http::HeaderValue;
use http::header::DATE;
use http_body::Body;
use pin_project_lite::pin_project;
use tako_rs_proto::h2::Reason;
use tako_rs_proto::h2::conn::Config;
use tako_rs_proto::h2::conn::Connection;
use tako_rs_proto::h2::conn::Event;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use super::Graceful;
use super::ShutdownSignal;
use super::connection_router;
use super::http_date;
use super::respond;
use crate::body::BodySender;
use crate::body::TakoBody;
use crate::conn_info::ConnInfo;
use crate::router::Router;
use crate::types::Request;
use crate::types::Response;

mod request;

/// Bytes waiting for the socket before the connection stops reading.
const WRITE_HIGH_WATER: usize = 1 << 20;
const MAX_IOV: usize = 64;
/// Loop turns per poll before yielding, so one busy connection cannot starve its worker.
const POLL_BUDGET: usize = 32;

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
  let driver = Driver::new(io, options, sleep, move |req| {
    respond(Arc::clone(&router), req, &info)
  });
  Graceful::new(driver, Driver::graceful_shutdown, stopping).await
}

/// A repeating timer: `period` apart, on the runtime's sleep future.
struct Tick<Z> {
  period: Duration,
  timer: Pin<Box<Z>>,
}

/// The idle deadline, checked on a half-timeout tick.
struct Idle<Z> {
  tick: Tick<Z>,
  /// A request arrived since the last tick.
  busy: bool,
  quiet_ticks: u8,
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
  /// Handlers that did not finish on their first poll.
  handlers: FuturesUnordered<Tagged<Pin<Box<F>>>>,
  aborts: HashMap<u32, AbortHandle>,
  uploads: HashMap<u32, BodySender>,
  bodies: Vec<(u32, TakoBody)>,
  writing: VecDeque<Bytes>,
  chunks: Vec<Bytes>,
  backlog: usize,
  read_closed: bool,
  closing: bool,
  flushed: bool,
  /// One `Date` per poll: reading the clock can be a syscall on virtual machines.
  date: Option<HeaderValue>,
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
      handlers: FuturesUnordered::new(),
      aborts: HashMap::new(),
      uploads: HashMap::new(),
      bodies: Vec::new(),
      writing: VecDeque::new(),
      chunks: Vec::new(),
      backlog: 0,
      read_closed: false,
      closing: false,
      flushed: true,
      date: None,
      stream_buffer: options.stream_buffer,
      keep_alive: options.keep_alive.map(|period| Tick {
        period,
        timer: Box::pin(sleep(period)),
      }),
      idle: options.idle_timeout.map(|timeout| {
        let period = timeout / 2;
        Idle {
          tick: Tick {
            period,
            timer: Box::pin(sleep(period)),
          },
          busy: false,
          quiet_ticks: 0,
        }
      }),
      sleep,
    }
  }

  fn poll_timers(&mut self, cx: &mut Context<'_>) {
    if let Some(tick) = &mut self.keep_alive {
      while tick.timer.as_mut().poll(cx).is_ready() {
        if self.engine.ping_outstanding() {
          self.closing = true;
          return;
        }
        self.engine.ping();
        tick.timer = Box::pin((self.sleep)(tick.period));
      }
    }
    if let Some(idle) = &mut self.idle {
      while idle.tick.timer.as_mut().poll(cx).is_ready() {
        if idle.busy || self.engine.active_streams() > 0 || !self.handlers.is_empty() {
          idle.quiet_ticks = 0;
        } else {
          idle.quiet_ticks += 1;
        }
        // Two quiet ticks in a row: idle for 1 to 1.5 times the timeout.
        if idle.quiet_ticks >= 2 {
          self.engine.shutdown();
          self.closing = true;
          return;
        }
        idle.busy = false;
        idle.tick.timer = Box::pin((self.sleep)(idle.tick.period));
      }
    }
  }

  fn graceful_shutdown(self: Pin<&mut Self>) {
    self.get_mut().engine.shutdown();
  }

  fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let input = self.engine.input();
    if input.capacity() - input.len() < 4096 {
      input.reserve(16 << 10);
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
            idle.busy = true;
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
          self.uploads.remove(&stream_id);
          self.bodies.retain(|(id, _)| *id != stream_id);
        }
        Event::GoAway { .. } => {}
      }
    }
    self.events = events;
  }

  /// Most handlers finish on their first poll; only one that waits joins `handlers`.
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
    let Some(req) = request::build(head, body) else {
      self.uploads.remove(&stream_id);
      self.engine.reset(stream_id, Reason::PROTOCOL_ERROR);
      return;
    };
    let mut future = Box::pin((self.start)(req));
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
    let date =
      (!parts.headers.contains_key(DATE)).then(|| self.date.get_or_insert_with(http_date).clone());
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
        self.backlog += chunk.len();
        self.writing.push_back(chunk);
      }
      self.flushed = false;
    }
    let mut wrote = false;
    while !self.writing.is_empty() {
      let mut slices = [IoSlice::new(&[]); MAX_IOV];
      let count = self.writing.len().min(MAX_IOV);
      for (slice, chunk) in slices.iter_mut().zip(&self.writing) {
        *slice = IoSlice::new(chunk);
      }
      let written = match Pin::new(&mut self.io).poll_write_vectored(cx, &slices[..count]) {
        Poll::Ready(result) => result?,
        Poll::Pending if wrote => return Poll::Ready(Ok(true)),
        Poll::Pending => return Poll::Pending,
      };
      if written == 0 {
        return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
      }
      wrote = true;
      self.backlog -= written;
      let mut left = written;
      while left > 0 {
        let Some(front) = self.writing.front_mut() else {
          break;
        };
        if front.len() <= left {
          left -= front.len();
          self.writing.pop_front();
        } else {
          front.advance(left);
          left = 0;
        }
      }
    }
    if !self.flushed {
      ready!(Pin::new(&mut self.io).poll_flush(cx))?;
      self.flushed = true;
    }
    Poll::Ready(Ok(wrote))
  }

  fn finished(&self) -> bool {
    if !self.writing.is_empty() || !self.flushed {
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
    this.date = None;
    this.poll_timers(cx);
    for _ in 0..POLL_BUDGET {
      let mut progress = false;
      if !this.read_closed
        && !this.closing
        && this.backlog < WRITE_HIGH_WATER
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
