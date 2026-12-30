//! HTTP/1.1 on tako's own parser: one request at a time, and the responses to pipelined
//! requests written together.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use http::StatusCode;
use http_body::Body;
use tako_rs_proto::h1;
use tako_rs_proto::h1::BodyDecoder;
use tako_rs_proto::h1::BodyEncoder;
use tako_rs_proto::h1::Limits;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::oneshot;

use super::Graceful;
use super::ShutdownSignal;
use super::UpgradeRegistry;
use super::buffers;
use super::guard;
use super::guard::internal_error;
use super::wire::Idle;
use super::wire::Linger;
use super::wire::POLL_BUDGET;
use super::wire::PollDate;
use super::wire::RESPONSE_BUFFER;
use super::wire::Stall;
use crate::body::TakoBody;
use crate::rt;
use crate::types::Request;
use crate::types::Response;
use crate::upgrade::Upgraded;

mod batch;
mod file;
mod half_close;
mod input;
mod options;
mod output;
mod request;
mod response;
mod socket;
mod upload;

pub use file::SendFile;
use half_close::HalfClose;
use input::Input;
pub use options::H1Options;
use output::Output;
use socket::Close;
pub use socket::SocketCalls;
use upload::Failure;
use upload::Upload;

/// Pipelined requests answered before their responses are written.
const PIPELINE_BATCH: usize = 64;
/// A body up to this size that is already buffered goes to the handler whole.
const WHOLE_BODY: usize = 64 << 10;

const HANDLER: &str = "HTTP/1.1 request handler";
const BODY: &str = "HTTP/1.1 response body";

/// Serves one HTTP/1.1 connection with `start` answering each request.
pub(super) fn serve<S, M, F>(
  io: S,
  calls: SocketCalls<S>,
  options: H1Options,
  stopping: Arc<ShutdownSignal>,
  start: M,
) -> impl Future<Output = io::Result<()>>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  let driver = Driver::new(io, calls, options, start);
  Graceful::new(driver, Driver::graceful_shutdown, stopping)
}

enum Phase {
  Handler,
  Body(TakoBody, BodyEncoder),
  /// The socket takes the body from the page cache.
  File(TakoBody, BodyEncoder),
  Sent,
}

/// The request in flight and its response.
struct Exchange {
  meta: response::Exchange,
  upgrade: Option<oneshot::Sender<Upgraded>>,
  /// A `101` went out; the connection is handed over once it is flushed.
  upgrading: bool,
  /// The client asked to close after this exchange, so it sends nothing more.
  last: bool,
  phase: Phase,
}

/// What a poll does first.
#[derive(Default, PartialEq, Eq)]
enum First {
  #[default]
  Exchange,
  /// The exchange spent the task's budget in the last poll, which left none to read and write.
  Socket,
}

struct Driver<S, M, F> {
  io: Option<S>,
  calls: SocketCalls<S>,
  read: BytesMut,
  output: Output,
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
  close: Close,
  plain_tcp: bool,
  half_close: HalfClose,
  stall: Stall,
  first: First,
  linger: Linger,
  date: PollDate,
  idle: Option<Idle>,
}

impl<S, M, F> Driver<S, M, F>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  fn new(io: S, calls: SocketCalls<S>, options: H1Options, start: M) -> Self {
    Self {
      io: Some(io),
      calls,
      read: BytesMut::new(),
      output: Output::new(),
      start,
      handler: Box::pin(None),
      limits: options.limits,
      keep_alive: options.keep_alive,
      upgrades: options.upgrades,
      exchange: None,
      upload: Upload::Done,
      input: Input::Wanted,
      closing: false,
      close: Close::Plain,
      plain_tcp: options.plain_tcp,
      half_close: HalfClose::new(options.half_close_timeout),
      stall: Stall::new(options.send_timeout),
      first: First::Exchange,
      linger: Linger::default(),
      date: PollDate::default(),
      idle: options.idle_timeout.map(Idle::new),
    }
  }

  fn graceful_shutdown(self: Pin<&mut Self>) {
    let this = self.get_mut();
    this.closing = true;
    if let Some(exchange) = &mut this.exchange {
      exchange.meta.keep_alive = false;
    }
  }

  fn poll_timers(&mut self, cx: &mut Context<'_>) {
    let active = self.exchange.is_some();
    if let Some(idle) = &mut self.idle
      && idle.expired(cx, active)
    {
      self.closing = true;
    }
  }

  /// Answers every request the buffer holds as far as it can without I/O.
  fn advance(&mut self, cx: &mut Context<'_>) -> bool {
    let mut progress = false;
    let mut fields = h1::FieldList::new();
    for _ in 0..PIPELINE_BATCH {
      if self.exchange.is_none() {
        if self.closing || self.output.is_batch() {
          self.want_input(false);
          return progress;
        }
        match h1::RequestHead::parse(&mut self.read, &self.limits, &mut fields) {
          Ok(Some(ref head)) => self.begin(head),
          // The buffer stops growing at the limit, so a head that filled it cannot end within it.
          Ok(None) if self.read.len() >= self.limits.max_head_len => {
            self.reject(h1::Error::TooLarge);
            return true;
          }
          Ok(None) => {
            self.want_input(true);
            self.closing = self.input == Input::Closed;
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

  fn begin(&mut self, head: &h1::RequestHead<'_>) {
    if let Some(idle) = &mut self.idle {
      idle.touch();
    }
    let meta = response::Exchange {
      version: head.version,
      head_request: head.method() == b"HEAD",
      keep_alive: self.keep_alive && head.keep_alive,
    };
    let upgrade = head.upgrade;
    let body = match head.framing {
      h1::Framing::None => TakoBody::empty(),
      framing => {
        let mut decoder = BodyDecoder::new(framing, self.limits);
        // A body that came in with its head needs neither a channel nor a `100 Continue`.
        if let Some(data) = decoder.decode_buffered(&mut self.read, WHOLE_BODY) {
          TakoBody::from(data)
        } else {
          self.channel(decoder, head.expect_continue)
        }
      }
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
      last: !head.keep_alive,
      phase: Phase::Handler,
    });
    let handler = &mut self.handler;
    let start = &mut self.start;
    // A panic leaves the slot empty, which `drive` answers.
    let _ = guard::catch(HANDLER, || handler.set(Some(start(request))));
  }

  /// A body still on its way in, fed to the handler as it arrives.
  fn channel(&mut self, decoder: BodyDecoder, expect_continue: bool) -> TakoBody {
    if expect_continue {
      self
        .output
        .buf()
        .put_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    let (sender, body) = TakoBody::channel();
    self.upload = Upload::Feeding {
      decoder,
      sender,
      queued: 0,
      piece: 0,
    };
    body
  }

  /// Answers a head that cannot be served, then closes.
  fn reject(&mut self, error: h1::Error) {
    response::rejection(self.output.buf(), error, self.date.get());
    self.linger.cap();
    self.closing = true;
    self.want_input(false);
  }

  fn feed(&mut self, cx: &mut Context<'_>) -> bool {
    let fed = self.upload.feed(&mut self.read, cx);
    self.want_input(fed.needs_input);
    if let Some(failure) = fed.failed {
      if failure == Failure::Malformed {
        self.linger.cap();
      }
      self.abort();
    } else if fed.needs_input && self.input == Input::Closed {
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
      exchange.last = false;
    }
  }

  fn drive(&mut self, cx: &mut Context<'_>) -> bool {
    let mut progress = false;
    if self
      .exchange
      .as_ref()
      .is_some_and(|exchange| matches!(exchange.phase, Phase::Handler))
    {
      let answer = match self.handler.as_mut().as_pin_mut() {
        Some(handler) => match guard::poll(HANDLER, handler, cx) {
          Poll::Ready(answer) => answer,
          Poll::Pending => return false,
        },
        None => Err(guard::Panicked),
      };
      // Dropped before `respond`, which must see a request body a panicked handler let go of.
      self.handler.set(None);
      self.respond(answer.unwrap_or_else(|guard::Panicked| internal_error()));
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
    // Skipping that much unread body costs more than a new connection, so this one closes.
    if self.upload.abandoned_beyond_drain() {
      exchange.meta.keep_alive = false;
    }
    let exact = body.size_hint().exact();
    let (mut encoder, keep_alive) = exchange.meta.head(
      self.output.buf(),
      parts.status,
      &parts.headers,
      exact,
      &mut self.date,
    );
    exchange.meta.keep_alive = keep_alive && !exchange.upgrading;
    // Once written, the map serves a later request or response on this thread.
    crate::recycle::recycle_headers(parts.headers);
    if exchange.upgrading || encoder == BodyEncoder::None {
      exchange.phase = Phase::Sent;
      return;
    }
    // One that is buffered has a known length.
    if !body.is_buffered() {
      if encoder == BodyEncoder::Close {
        self.close = Close::CutsBody;
      }
      let direct = self.calls.send_file.is_some() && file::is_sendable(&body, encoder);
      exchange.phase = if direct {
        Phase::File(body, encoder)
      } else {
        Phase::Body(body, encoder)
      };
      return;
    }
    let written = match body.into_owned() {
      Ok(data) => self.output.body_owned(&mut encoder, data),
      Err(body) => {
        let data = body.into_full_bytes().unwrap_or_default();
        self.output.body(&mut encoder, data)
      }
    };
    let complete = written && self.output.end_body(encoder, None);
    exchange.meta.keep_alive &= complete;
    exchange.phase = Phase::Sent;
  }

  /// Writes a streamed body as far as it is ready and the socket keeps up.
  fn poll_body(&mut self, cx: &mut Context<'_>) -> bool {
    let Some(exchange) = &mut self.exchange else {
      return false;
    };
    let Phase::Body(body, encoder) = &mut exchange.phase else {
      return false;
    };
    let mut progress = false;
    let complete = loop {
      if self.output.backlog() >= RESPONSE_BUFFER {
        return progress;
      }
      match guard::catch(BODY, || Pin::new(&mut *body).poll_frame(cx)) {
        Ok(Poll::Ready(Some(Ok(frame)))) => {
          progress = true;
          match frame.into_data() {
            Ok(data) => {
              if !self.output.body(encoder, data) {
                break false;
              }
              if body.is_end_stream() {
                break self.output.end_body(*encoder, None);
              }
            }
            Err(frame) => {
              let trailers = frame.into_trailers().ok();
              break self.output.end_body(*encoder, trailers.as_ref());
            }
          }
        }
        Ok(Poll::Ready(None)) => break self.output.end_body(*encoder, None),
        // The client sees the body cut short, as the connection closes without its end.
        Ok(Poll::Ready(Some(Err(_)))) | Err(guard::Panicked) => break false,
        Ok(Poll::Pending) => return progress,
      }
    };
    if complete && self.close == Close::CutsBody {
      self.close = Close::EndsBody;
    }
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
      let all_read = self.upload.is_done() && self.read.is_empty();
      if self.plain_tcp && exchange.last && all_read && self.input != Input::Closed {
        self.input = Input::Finished;
      }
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

  /// Gives the connection, with whatever the client sent past its head, to the upgrade.
  fn hand_over(&mut self) {
    let Some(exchange) = self.exchange.take() else {
      return;
    };
    if let (Some(sender), Some(io)) = (exchange.upgrade, self.io.take()) {
      // Copied, so the upgraded connection does not keep the read buffer for as long as it lives.
      let rest = Bytes::copy_from_slice(&self.read);
      buffers::give_back(&mut self.read);
      let _ = sender.send(Upgraded::new(io, rest));
    }
  }

  /// Whether the client has left the response that waits for it untouched for too long.
  fn is_stalled(&mut self, cx: &Context<'_>) -> bool {
    let sends_file = |exchange: &Exchange| matches!(exchange.phase, Phase::File(..));
    if self.output.is_idle() && !self.exchange.as_ref().is_some_and(sends_file) {
      self.stall.rest(cx);
      return false;
    }
    self.stall.ticked(cx) && self.stall.is_over()
  }

  fn upgrade_ready(&self) -> bool {
    self
      .exchange
      .as_ref()
      .is_some_and(|exchange| exchange.upgrading && matches!(exchange.phase, Phase::Sent))
  }
}

impl<S, M, F> Future for Driver<S, M, F>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  type Output = io::Result<()>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.get_mut();
    this.date.reset();
    this.poll_timers(cx);
    // The last read was in this very poll, and took all the socket had.
    let mut drained = false;
    for _ in 0..POLL_BUDGET {
      let socket_first = std::mem::take(&mut this.first) == First::Socket;
      let mut progress = !socket_first && this.advance(cx);
      let Some(io) = this.io.as_mut() else {
        return Poll::Ready(Ok(()));
      };
      let wrote = match this.output.poll_write(io, cx) {
        Poll::Ready(result) => result?,
        Poll::Pending => false,
      };
      if this.poll_file(cx) || wrote {
        this.half_close.restart();
        this.stall.moved();
        // A client still taking a response is not idle.
        if let Some(idle) = &mut this.idle {
          idle.touch();
        }
        progress = true;
      }
      if this.output.is_idle() && this.upgrade_ready() {
        this.hand_over();
        return Poll::Ready(Ok(()));
      }
      let watching = !progress && this.watches_client();
      if this.output.is_idle() && this.exchange.is_none() && this.closing {
        if this.close == Close::CutsBody {
          return Poll::Ready(Ok(()));
        }
        this.close = Close::Plain;
        // Nothing read from here on is parsed, and a rejected head left the buffer at its largest.
        buffers::give_back(&mut this.read);
        this.output.release();
        if this.may_close(drained, cx) {
          return Poll::Ready(Ok(()));
        }
        let Some(io) = this.io.as_mut() else {
          return Poll::Ready(Ok(()));
        };
        return this.linger.poll(io, cx);
      }
      if (watching || this.input == Input::Wanted)
        && let Poll::Ready(result) = this.poll_fill(cx, watching)
      {
        drained = result?;
        progress = true;
      }
      if !progress && !socket_first {
        if this.exchange.is_some() && rt::is_spent() {
          this.first = First::Socket;
        }
        if this.input == Input::Closed && this.half_close.expired(cx) {
          return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        if this.is_stalled(cx) {
          this.close = Close::CutsBody;
          return Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client left a response unread",
          )));
        }
        this.release_buffers();
        return Poll::Pending;
      }
    }
    cx.waker().wake_by_ref();
    Poll::Pending
  }
}
