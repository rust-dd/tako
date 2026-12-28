//! HTTP/1.1 on tako's own parser: one request at a time, and the responses to pipelined
//! requests written together.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use bytes::BufMut;
use bytes::BytesMut;
use http::StatusCode;
use http::header::DATE;
use http_body::Body;
use tako_rs_proto::h1;
use tako_rs_proto::h1::BodyDecoder;
use tako_rs_proto::h1::Limits;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::oneshot;

use super::Graceful;
use super::ShutdownSignal;
use super::UpgradeRegistry;
use super::connection_router;
use super::respond;
use super::wire::Idle;
use super::wire::POLL_BUDGET;
use super::wire::PollDate;
use super::wire::Writer;
use super::wire::poll_read;
use crate::body::TakoBody;
use crate::conn_info::ConnInfo;
use crate::router::Router;
use crate::types::Request;
use crate::types::Response;
use crate::upgrade::Upgraded;

mod request;
mod response;
mod upload;

use response::Framing;
use upload::Upload;

/// Response bytes waiting for the socket before a body is polled again.
const RESPONSE_BUFFER: usize = 256 << 10;
/// Pipelined requests answered before their responses are written.
const PIPELINE_BATCH: usize = 64;

/// Settings for [`serve_h1`].
#[derive(Clone)]
pub struct H1Options {
  pub limits: Limits,
  /// Serves more than one request per connection.
  pub keep_alive: bool,
  /// A connection without a request in flight closes after 1 to 1.5 times this long; that
  /// includes one still sending its request head.
  pub idle_timeout: Option<Duration>,
  /// Where upgraded connections register for graceful shutdown.
  pub upgrades: Option<UpgradeRegistry>,
}

impl Default for H1Options {
  fn default() -> Self {
    Self {
      limits: Limits::default(),
      keep_alive: true,
      idle_timeout: None,
      upgrades: None,
    }
  }
}

/// Serves one HTTP/1.1 connection until it closes, upgrades, or `stopping` drains it.
///
/// # Errors
///
/// The socket's I/O error, if reading or writing failed.
pub async fn serve_h1<S>(
  io: S,
  router: &Arc<Router>,
  info: ConnInfo,
  options: H1Options,
  stopping: Arc<ShutdownSignal>,
) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
  serve_h1_with(io, router, info, options, stopping, tokio::time::sleep).await
}

/// [`serve_h1`] on another runtime: `sleep` is its timer.
///
/// # Errors
///
/// The socket's I/O error, if reading or writing failed.
pub async fn serve_h1_with<S, T, Z>(
  io: S,
  router: &Arc<Router>,
  info: ConnInfo,
  options: H1Options,
  stopping: Arc<ShutdownSignal>,
  sleep: T,
) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  T: Fn(Duration) -> Z + Unpin,
  Z: Future<Output = ()>,
{
  let router = connection_router(router);
  let start = move |req| respond(Arc::clone(&router), req, &info);
  serve_h1_fn(io, options, stopping, sleep, start).await
}

/// [`serve_h1_with`] where `start` answers each request instead of a router.
///
/// # Errors
///
/// The socket's I/O error, if reading or writing failed.
pub async fn serve_h1_fn<S, M, F, T, Z>(
  io: S,
  options: H1Options,
  stopping: Arc<ShutdownSignal>,
  sleep: T,
  start: M,
) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
  T: Fn(Duration) -> Z + Unpin,
  Z: Future<Output = ()>,
{
  let driver = Driver::new(io, options, sleep, start);
  Graceful::new(driver, Driver::graceful_shutdown, stopping).await
}

enum Phase {
  Handler,
  Body(TakoBody, Framing),
  Sent,
}

/// The request in flight and its response.
struct Exchange {
  meta: response::Exchange,
  upgrade: Option<oneshot::Sender<Upgraded>>,
  /// A `101` went out; the connection is handed over once it is flushed.
  upgrading: bool,
  phase: Phase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
  Wanted,
  Paused,
  Closed,
}

struct Driver<S, M, F, T, Z> {
  io: Option<S>,
  read: BytesMut,
  out: BytesMut,
  writer: Writer,
  start: M,
  /// Allocated once per connection and reused by every request.
  handler: Pin<Box<Option<F>>>,
  limits: Limits,
  keep_alive: bool,
  upgrades: Option<UpgradeRegistry>,
  exchange: Option<Exchange>,
  upload: Upload,
  input: Input,
  /// No request is started after the one in flight.
  closing: bool,
  date: PollDate,
  sleep: T,
  idle: Option<Idle<Z>>,
}

impl<S, M, F, T, Z> Driver<S, M, F, T, Z>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
  T: Fn(Duration) -> Z + Unpin,
  Z: Future<Output = ()>,
{
  fn new(io: S, options: H1Options, sleep: T, start: M) -> Self {
    Self {
      io: Some(io),
      read: BytesMut::with_capacity(8 << 10),
      out: BytesMut::with_capacity(8 << 10),
      writer: Writer::default(),
      start,
      handler: Box::pin(None),
      limits: options.limits,
      keep_alive: options.keep_alive,
      upgrades: options.upgrades,
      exchange: None,
      upload: Upload::Done,
      input: Input::Wanted,
      closing: false,
      date: PollDate::default(),
      idle: options
        .idle_timeout
        .map(|timeout| Idle::new(timeout, &sleep)),
      sleep,
    }
  }

  fn graceful_shutdown(self: Pin<&mut Self>) {
    let this = self.get_mut();
    this.closing = true;
    if let Some(exchange) = &mut this.exchange {
      exchange.meta.keep_alive = false;
    }
  }

  fn want_input(&mut self, wanted: bool) {
    if self.input != Input::Closed {
      self.input = if wanted { Input::Wanted } else { Input::Paused };
    }
  }

  fn poll_timers(&mut self, cx: &mut Context<'_>) {
    let active = self.exchange.is_some();
    if let Some(idle) = &mut self.idle
      && idle.expired(cx, &self.sleep, active)
    {
      self.closing = true;
    }
  }

  /// Answers every request the buffer holds as far as it can without I/O.
  fn advance(&mut self, cx: &mut Context<'_>) -> bool {
    let mut progress = false;
    for _ in 0..PIPELINE_BATCH {
      if self.exchange.is_none() {
        if self.closing || self.writer.backlog() + self.out.len() >= RESPONSE_BUFFER {
          self.want_input(false);
          return progress;
        }
        match h1::parse_request(&mut self.read, &self.limits) {
          Ok(Some(head)) => self.begin(head),
          Ok(None) => {
            self.want_input(true);
            return progress;
          }
          Err(error) => {
            self.reject(error);
            return true;
          }
        }
        progress = true;
      }
      progress |= self.feed(cx);
      progress |= self.drive(cx);
      if !self.complete() {
        return progress;
      }
      progress = true;
    }
    progress
  }

  fn begin(&mut self, head: h1::RequestHead) {
    if let Some(idle) = &mut self.idle {
      idle.touch();
    }
    let meta = response::Exchange {
      version: head.version,
      head_request: head.method[..] == *b"HEAD",
      keep_alive: self.keep_alive && head.keep_alive,
    };
    let upgrade = head.upgrade;
    let body = if head.framing == h1::Framing::None {
      TakoBody::empty()
    } else {
      if head.expect_continue {
        self.out.put_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
      }
      let (sender, body) = TakoBody::channel();
      self.upload = Upload::Feeding {
        decoder: BodyDecoder::new(head.framing, self.limits),
        sender,
        queued: 0,
      };
      body
    };
    let Some(mut request) = request::build(head, body) else {
      self.upload = Upload::Done;
      self.reject(h1::Error::Malformed);
      return;
    };
    let mut sender = None;
    if upgrade {
      let (tx, on_upgrade) = crate::upgrade::pending();
      request.extensions_mut().insert(on_upgrade);
      if let Some(registry) = &self.upgrades {
        request.extensions_mut().insert(registry.clone());
      }
      sender = Some(tx);
    }
    self.exchange = Some(Exchange {
      meta,
      upgrade: sender,
      upgrading: false,
      phase: Phase::Handler,
    });
    self.handler.set(Some((self.start)(request)));
  }

  /// Answers a head that cannot be served, then closes.
  fn reject(&mut self, error: h1::Error) {
    let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST);
    h1::status_line(
      &mut self.out,
      h1::Version::Http11,
      status.as_u16(),
      status.canonical_reason().unwrap_or(""),
    );
    h1::field(&mut self.out, b"content-length", b"0");
    h1::field(&mut self.out, b"connection", b"close");
    h1::field(&mut self.out, b"date", self.date.get().as_bytes());
    h1::end_head(&mut self.out);
    self.closing = true;
    self.want_input(false);
  }

  fn feed(&mut self, cx: &mut Context<'_>) -> bool {
    let fed = self.upload.feed(&mut self.read, cx);
    self.want_input(fed.needs_input);
    if fed.failed {
      self.abort();
    }
    fed.progress
  }

  /// The request body cannot be read to its end, so the connection cannot carry another one.
  fn abort(&mut self) {
    self.upload = Upload::Done;
    self.closing = true;
    self.want_input(false);
    if let Some(exchange) = &mut self.exchange {
      exchange.meta.keep_alive = false;
    }
  }

  fn drive(&mut self, cx: &mut Context<'_>) -> bool {
    let mut progress = false;
    if self
      .exchange
      .as_ref()
      .is_some_and(|exchange| matches!(exchange.phase, Phase::Handler))
    {
      let Some(handler) = self.handler.as_mut().as_pin_mut() else {
        return false;
      };
      let Poll::Ready(response) = handler.poll(cx) else {
        return false;
      };
      self.handler.set(None);
      self.respond(response);
      progress = true;
    }
    progress | self.poll_body(cx)
  }

  fn respond(&mut self, response: Response) {
    let Some(exchange) = &mut self.exchange else {
      return;
    };
    let (parts, body) = response.into_parts();
    if parts.status == StatusCode::SWITCHING_PROTOCOLS
      && exchange
        .upgrade
        .as_ref()
        .is_some_and(|sender| !sender.is_closed())
    {
      exchange.upgrading = true;
    } else {
      // A 101 nobody takes the connection for cannot be followed by another request.
      if parts.status == StatusCode::SWITCHING_PROTOCOLS {
        exchange.meta.keep_alive = false;
      }
      exchange.upgrade = None;
    }
    self.out.reserve(4096);
    let date = (!parts.headers.contains_key(DATE)).then(|| self.date.get());
    let exact = body.size_hint().exact();
    let (mut framing, keep_alive) = response::head(
      &mut self.out,
      parts.status,
      &parts.headers,
      exact,
      &exchange.meta,
      date,
    );
    exchange.meta.keep_alive = keep_alive && !exchange.upgrading;
    if exchange.upgrading || framing == Framing::None {
      exchange.phase = Phase::Sent;
      return;
    }
    if !body.is_buffered() {
      exchange.phase = Phase::Body(body, framing);
      return;
    }
    let data = body.into_full_bytes().unwrap_or_default();
    let complete = response::data(&mut self.out, &mut self.writer, &mut framing, data)
      && response::finish(&mut self.out, framing, None);
    exchange.meta.keep_alive &= complete;
    exchange.phase = Phase::Sent;
  }

  /// Writes a streamed body as far as it is ready and the socket keeps up.
  fn poll_body(&mut self, cx: &mut Context<'_>) -> bool {
    let Some(exchange) = &mut self.exchange else {
      return false;
    };
    let Phase::Body(body, framing) = &mut exchange.phase else {
      return false;
    };
    let mut progress = false;
    let complete = loop {
      if self.writer.backlog() + self.out.len() >= RESPONSE_BUFFER {
        return progress;
      }
      match Pin::new(&mut *body).poll_frame(cx) {
        Poll::Ready(Some(Ok(frame))) => {
          progress = true;
          match frame.into_data() {
            Ok(data) => {
              if !response::data(&mut self.out, &mut self.writer, framing, data) {
                break false;
              }
              if body.is_end_stream() {
                break response::finish(&mut self.out, *framing, None);
              }
            }
            Err(frame) => {
              let trailers = frame.into_trailers().ok();
              break response::finish(&mut self.out, *framing, trailers.as_ref());
            }
          }
        }
        Poll::Ready(None) => break response::finish(&mut self.out, *framing, None),
        // The client sees the body cut short, as the connection closes without its end.
        Poll::Ready(Some(Err(_))) => break false,
        Poll::Pending => return progress,
      }
    };
    exchange.meta.keep_alive &= complete;
    exchange.phase = Phase::Sent;
    true
  }

  /// Ends the exchange once its response is queued and its request body read.
  fn complete(&mut self) -> bool {
    let Some(exchange) = &self.exchange else {
      return false;
    };
    if !matches!(exchange.phase, Phase::Sent) || exchange.upgrading {
      return false;
    }
    if !exchange.meta.keep_alive {
      self.upload = Upload::Done;
      self.closing = true;
    }
    if !self.upload.is_done() {
      return false;
    }
    self.exchange = None;
    if let Some(idle) = &mut self.idle {
      idle.touch();
    }
    true
  }

  fn read_eof(&mut self) {
    self.input = Input::Closed;
    if !self.upload.is_done() {
      self.abort();
    }
  }

  /// Gives the connection, with whatever the client sent past its head, to the upgrade.
  fn hand_over(&mut self) {
    let Some(exchange) = self.exchange.take() else {
      return;
    };
    if let (Some(sender), Some(io)) = (exchange.upgrade, self.io.take()) {
      let _ = sender.send(Upgraded::new(io, self.read.split().freeze()));
    }
  }

  fn upgrade_ready(&self) -> bool {
    self
      .exchange
      .as_ref()
      .is_some_and(|exchange| exchange.upgrading && matches!(exchange.phase, Phase::Sent))
  }
}

impl<S, M, F, T, Z> Future for Driver<S, M, F, T, Z>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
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
      let mut progress = this.advance(cx);
      response::flush(&mut this.out, &mut this.writer);
      let Some(io) = this.io.as_mut() else {
        return Poll::Ready(Ok(()));
      };
      if let Poll::Ready(result) = this.writer.poll_write(io, cx) {
        progress |= result?;
      }
      if this.writer.is_idle() && this.upgrade_ready() {
        this.hand_over();
        return Poll::Ready(Ok(()));
      }
      let Some(io) = this.io.as_mut() else {
        return Poll::Ready(Ok(()));
      };
      if this.writer.is_idle()
        && this.exchange.is_none()
        && (this.closing || this.input == Input::Closed)
      {
        // A failed shutdown changes nothing: every response is already written.
        return Pin::new(io).poll_shutdown(cx).map(|_| Ok(()));
      }
      if this.input == Input::Wanted
        && let Poll::Ready(result) = poll_read(io, cx, &mut this.read)
      {
        if result? == 0 {
          this.read_eof();
        }
        progress = true;
      }
      if !progress {
        return Poll::Pending;
      }
    }
    cx.waker().wake_by_ref();
    Poll::Pending
  }
}
