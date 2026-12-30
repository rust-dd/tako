use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderMap;
use http::HeaderValue;
use http::header::DATE;
use http_body::Body;
use http_body::Frame;
use quinn_proto::StreamId;
use quinn_proto::WriteError;
use tako_rs_core::body::TakoBody;
use tako_rs_core::server_support::STALLED;
use tako_rs_core::server_support::guard;
use tako_rs_core::server_support::http_date;
use tako_rs_core::types::BoxError;
use tako_rs_core::types::Response;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::encode_head;
use tako_rs_proto::h3::conn::encode_trailers;
use tako_rs_proto::h3::frame;
use tako_rs_proto::h3::qpack::encode_fields;

use crate::quic::Quic;

/// Body bytes copied behind their frame head into one chunk; larger ones go out as they are.
const INLINE_BODY: usize = 4096;
/// Body frames one stream writes before it lets the other streams run.
const FRAME_BUDGET: usize = 32;
/// Polls of the body per drive: more than frames, since short pieces share those.
const POLL_BUDGET: usize = 256;
/// Short pieces gather until they have this many bytes. QUIC looks through all the chunks it still
/// holds for each packet, so thousands of tiny ones would take most of the time.
const TOGETHER: usize = 4 << 10;

/// A response on its way into the QUIC stream: at most two encoded chunks the stream has not
/// taken yet, and the rest of the body.
pub(super) struct Out {
  chunks: [Bytes; 2],
  queued: usize,
  body: Option<TakoBody>,
  /// Half send timeouts since the stream last took bytes.
  quiet: u8,
  /// The stream stays open after the head, as a WebTransport session's CONNECT stream does.
  #[cfg(feature = "webtransport")]
  open: bool,
}

pub(super) enum Progress {
  Done,
  /// Waiting for stream credit or for the body.
  Waiting,
  /// The stream was stopped or reset.
  Failed,
}

/// The encoded `date` line of a driver's responses, encoded again only when the second changes.
#[derive(Default)]
pub(super) struct DateLine {
  value: Option<HeaderValue>,
  line: BytesMut,
  /// The clock was read since the last [`expire`](Self::expire).
  current: bool,
}

impl DateLine {
  /// Makes the next response read the clock.
  pub(super) fn expire(&mut self) {
    self.current = false;
  }

  fn get(&mut self) -> &[u8] {
    if !std::mem::replace(&mut self.current, true) {
      let now = http_date();
      if self.value.as_ref() != Some(&now) {
        self.line.clear();
        encode_fields([(&b"date"[..], now.as_bytes(), false)], &mut self.line);
        self.value = Some(now);
      }
    }
    &self.line
  }
}

impl Out {
  /// Encodes the head into `buf`, the body behind it when it is at hand; `drive` must follow
  /// at once, as the head stays in `buf` until it splits it off.
  pub(super) fn new(response: Response, buf: &mut BytesMut, date: &mut DateLine) -> Self {
    let (parts, body) = response.into_parts();
    head(parts.status.as_u16(), &parts.headers, buf, date);
    // Once encoded, the map serves a later request or response on this thread.
    tako_rs_core::server_support::recycle_headers(parts.headers);
    let mut out = Self {
      chunks: [Bytes::new(), Bytes::new()],
      queued: 0,
      body: None,
      quiet: 0,
      #[cfg(feature = "webtransport")]
      open: false,
    };
    if !body.is_end_stream() {
      match body.into_owned() {
        Ok(data) if data.len() <= INLINE_BODY => {
          frame::data_head(data.len(), buf);
          buf.extend_from_slice(&data);
        }
        Ok(data) => out.data(Bytes::from(data), buf),
        Err(body) => out.body = Some(body),
      }
    }
    out
  }

  /// A response with only a status, such as 431 for a request head over the limit.
  pub(super) fn status(status: u16, buf: &mut BytesMut, date: &mut DateLine) -> Self {
    head(status, &HeaderMap::new(), buf, date);
    Self {
      chunks: [Bytes::new(), Bytes::new()],
      queued: 0,
      body: None,
      quiet: 0,
      #[cfg(feature = "webtransport")]
      open: false,
    }
  }

  /// Whether the stream has yet to take bytes it was given.
  pub(super) fn is_held(&self) -> bool {
    self.queued > 0
  }

  /// Counts half a send timeout; `true` once the client took nothing for too long.
  pub(super) fn count_stall(&mut self) -> bool {
    self.quiet += 1;
    self.quiet >= STALLED
  }

  /// A head whose stream stays open once it is out.
  #[cfg(feature = "webtransport")]
  pub(super) fn keep_open(mut self) -> Self {
    self.body = None;
    self.open = true;
    self
  }

  /// Ends an open stream, after `data` in a DATA frame if given.
  #[cfg(feature = "webtransport")]
  pub(super) fn finish_with(&mut self, data: Option<Bytes>, buf: &mut BytesMut) {
    self.open = false;
    if let Some(data) = data {
      self.data(data, buf);
    }
  }

  /// Writes what the stream takes, polling the body with the stream's waker, made on the first
  /// body that is not ready. Short pieces that are ready share a DATA frame and a chunk, the
  /// first ones with the head.
  pub(super) fn drive(
    &mut self,
    quic: &mut Quic,
    id: StreamId,
    buf: &mut BytesMut,
    waker: &mut Option<Waker>,
    make: impl Fn() -> Waker,
  ) -> Progress {
    let mut polls = POLL_BUDGET;
    for _ in 0..FRAME_BUDGET {
      let mut waiting = false;
      let mut shared = None;
      while self.queued == 0
        && buf.len() < TOGETHER
        && !waiting
        && polls > 0
        && let Some(body) = &mut self.body
      {
        polls -= 1;
        match poll_body(body, waker, &make) {
          Poll::Pending => waiting = true,
          Poll::Ready(None) => self.body = None,
          Poll::Ready(Some(Err(_))) => {
            // Drops a head and pieces not sealed yet.
            buf.clear();
            let _ = quic
              .send_stream(id)
              .reset(super::varint(Code::H3_INTERNAL_ERROR));
            return Progress::Failed;
          }
          Poll::Ready(Some(Ok(frame))) => {
            let ended = body.is_end_stream();
            match frame.into_data() {
              Ok(data) => {
                if data.len() > INLINE_BODY {
                  self.data(data, buf);
                } else if let Some(start) = shared {
                  frame::extend_data(start, &data, buf);
                } else if ended {
                  self.data(data, buf);
                } else if !data.is_empty() {
                  shared = Some(frame::open_data(&data, buf));
                }
                if ended {
                  self.body = None;
                }
              }
              Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                  encode_trailers(fields(&trailers), buf);
                }
                self.body = None;
              }
            }
          }
        }
      }
      self.seal(buf);
      // Writes until QUIC says Blocked: only that registers the stream for Writable.
      while self.queued > 0 {
        match quic.write(id, &mut self.chunks[..self.queued]) {
          Ok(written) if written.bytes > 0 => {
            self.quiet = 0;
            self.consume(written.chunks);
          }
          Ok(_) | Err(WriteError::Blocked) => return Progress::Waiting,
          Err(_) => return Progress::Failed,
        }
      }
      #[cfg(feature = "webtransport")]
      let waiting = waiting || self.open;
      if waiting {
        return Progress::Waiting;
      }
      if self.body.is_none() {
        let _ = quic.send_stream(id).finish();
        return Progress::Done;
      }
      if polls == 0 {
        break;
      }
    }
    waker.get_or_insert_with(make).wake_by_ref();
    Progress::Waiting
  }

  fn data(&mut self, data: Bytes, buf: &mut BytesMut) {
    if data.is_empty() {
      return;
    }
    frame::data_head(data.len(), buf);
    if data.len() <= INLINE_BODY {
      buf.extend_from_slice(&data);
    } else {
      self.seal(buf);
      self.push(data);
    }
  }

  /// Moves what `buf` holds into a chunk of its own.
  fn seal(&mut self, buf: &mut BytesMut) {
    if !buf.is_empty() {
      self.push(buf.split().freeze());
    }
  }

  fn push(&mut self, chunk: Bytes) {
    self.chunks[self.queued] = chunk;
    self.queued += 1;
  }

  fn consume(&mut self, written: usize) {
    if written == 0 {
      return;
    }
    if written == 1 && self.queued == 2 {
      self.chunks[0] = std::mem::take(&mut self.chunks[1]);
    }
    self.queued -= written;
  }
}

fn head(status: u16, headers: &HeaderMap, buf: &mut BytesMut, date: &mut DateLine) {
  if buf.capacity() < 1024 {
    buf.reserve(16 << 10);
  }
  let date = if headers.contains_key(DATE) {
    &[]
  } else {
    date.get()
  };
  encode_head(status, date, fields(headers), buf);
}

fn fields(headers: &HeaderMap) -> impl Iterator<Item = (&[u8], &[u8], bool)> {
  headers.iter().map(|(name, value)| {
    (
      name.as_str().as_bytes(),
      value.as_bytes(),
      value.is_sensitive(),
    )
  })
}

/// The first poll needs no waker, as most bodies are ready and a stream waker allocates. A body
/// that panics fails as one that errs.
fn poll_body(
  body: &mut TakoBody,
  waker: &mut Option<Waker>,
  make: &impl Fn() -> Waker,
) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
  let polled = guard::catch("HTTP/3 response body", || {
    if let Some(waker) = waker {
      return Pin::new(&mut *body).poll_frame(&mut Context::from_waker(waker));
    }
    if let Poll::Ready(frame) =
      Pin::new(&mut *body).poll_frame(&mut Context::from_waker(Waker::noop()))
    {
      return Poll::Ready(frame);
    }
    let waker = waker.insert(make());
    Pin::new(&mut *body).poll_frame(&mut Context::from_waker(waker))
  });
  polled.unwrap_or_else(|guard::Panicked| Poll::Ready(Some(Err("response body panicked".into()))))
}
