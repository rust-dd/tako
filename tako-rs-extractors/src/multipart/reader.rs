//! Splits a form into its parts. It holds one frame of the body at a time, and the data of a
//! field are slices of it.

use std::pin::Pin;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use http_body::Body;
use memchr::memmem;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::body::BodyReadError;
use tako_rs_core::extractors::body::Intake;

use super::MultipartConfig;
use super::MultipartError;
use super::head::Head;

/// The most a part's headers take when they arrive in several frames.
const MAX_HEAD: usize = 16 * 1024;
/// How many frames behind the last boundary are read.
const MAX_EPILOGUE: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
  /// Text before the first boundary.
  Preamble,
  /// Behind a boundary: the end of the form, or the headers of a part.
  Head,
  Data,
  Done,
  Failed,
}

/// Only reached through `&mut`; the mutex makes the reader `Sync`, so that a handler can keep a
/// field's name over an `await`.
struct Source {
  body: TakoBody,
  meter: Option<Meter>,
}

/// Counts what typed extraction keeps toward the memory budget while the client is awaited.
struct Meter {
  intake: Intake,
  /// What the finished fields keep.
  finished: usize,
  /// The most the current field keeps; a longer one goes to disk whole.
  cap: usize,
}

pub(super) struct Reader {
  source: Mutex<Source>,
  frame: Bytes,
  /// `\r\n--` and the boundary.
  delimiter: memmem::Finder<'static>,
  /// How much of the delimiter the last frame ended with.
  matched: usize,
  state: State,
  /// Headers that began in an earlier frame.
  head: BytesMut,
  received: u64,
  /// The length the client declared.
  declared: Option<u64>,
  field: u64,
  total_limit: u64,
  field_limit: u64,
}

impl Reader {
  pub(super) fn new(
    body: TakoBody,
    declared: Option<u64>,
    delimiter: memmem::Finder<'static>,
    config: &MultipartConfig,
    intake: Option<Intake>,
  ) -> Self {
    Self {
      source: Mutex::new(Source {
        body,
        meter: intake.map(|intake| Meter {
          intake,
          finished: 0,
          cap: usize::MAX,
        }),
      }),
      frame: Bytes::new(),
      delimiter,
      // The first boundary may begin the body, without a line break before it.
      matched: 2,
      state: State::Preamble,
      head: BytesMut::new(),
      received: 0,
      declared,
      field: 0,
      total_limit: config.total_size_limit.unwrap_or(u64::MAX),
      field_limit: config.per_part_size_limit.unwrap_or(u64::MAX),
    }
  }

  fn meter(&mut self) -> Option<&mut Meter> {
    let source = self.source.get_mut();
    source.unwrap_or_else(|e| e.into_inner()).meter.as_mut()
  }

  /// The next field keeps at most `cap` bytes in memory.
  pub(super) fn begin(&mut self, cap: u64) {
    if let Some(meter) = self.meter() {
      meter.cap = usize::try_from(cap).unwrap_or(usize::MAX);
    }
  }

  pub(super) fn end(&mut self) {
    let len = usize::try_from(self.field).unwrap_or(usize::MAX);
    if let Some(meter) = self.meter()
      && len <= meter.cap
    {
      meter.finished = meter.finished.saturating_add(len);
    }
  }

  /// The most that can be left of the current field, if the client declared a length.
  pub(super) fn left(&self) -> Option<usize> {
    let ahead = self.declared?.saturating_sub(self.received);
    usize::try_from(ahead.min(self.field_limit))
      .ok()
      .map(|left| left.saturating_add(self.frame.len()))
  }

  /// Whether the current field has no more data.
  pub(super) fn field_ended(&self) -> bool {
    self.state != State::Data
  }

  pub(super) fn failed(&self) -> bool {
    self.state == State::Failed
  }

  /// Skips what is left of the current field and reads the headers of the next one.
  pub(super) fn poll_head(
    &mut self,
    cx: &mut Context<'_>,
  ) -> Poll<Result<Option<Head>, MultipartError>> {
    let polled = self.poll_next_head(cx);
    self.fail(&polled);
    polled
  }

  /// The next data of the current field, `None` at its end.
  pub(super) fn poll_data(
    &mut self,
    cx: &mut Context<'_>,
  ) -> Poll<Result<Option<Bytes>, MultipartError>> {
    match self.state {
      State::Data => {}
      State::Failed => return Poll::Ready(Err(MultipartError::Incomplete)),
      _ => return Poll::Ready(Ok(None)),
    }
    let polled = self.poll_piece(cx);
    self.fail(&polled);
    polled
  }

  fn fail<T>(&mut self, polled: &Poll<Result<T, MultipartError>>) {
    if matches!(polled, Poll::Ready(Err(_))) {
      self.state = State::Failed;
      self.frame = Bytes::new();
    }
  }

  fn poll_next_head(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Head>, MultipartError>> {
    loop {
      match self.state {
        State::Preamble | State::Data => {
          ready!(self.poll_piece(cx))?;
        }
        State::Head => {
          return self.poll_lines(cx);
        }
        State::Done => return Poll::Ready(Ok(None)),
        State::Failed => return Poll::Ready(Err(MultipartError::Incomplete)),
      }
    }
  }

  /// What comes before the next boundary, piece by piece, and `None` once it is behind.
  fn poll_piece(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Bytes>, MultipartError>> {
    let piece = loop {
      if self.frame.is_empty() {
        ready!(self.poll_frame(cx))?;
      }
      let delimiter = self.delimiter.needle();
      if self.matched > 0 {
        let rest = &delimiter[self.matched..];
        let len = rest.len().min(self.frame.len());
        if self.frame[..len] != rest[..len] {
          let piece = Bytes::copy_from_slice(&delimiter[..self.matched]);
          self.matched = 0;
          break piece;
        }
        self.frame.advance(len);
        self.matched += len;
        if self.matched < delimiter.len() {
          continue;
        }
        self.matched = 0;
        self.state = State::Head;
        return Poll::Ready(Ok(None));
      }
      if let Some(at) = self.delimiter.find(&self.frame) {
        let piece = self.frame.split_to(at);
        self.frame.advance(delimiter.len());
        let was = std::mem::replace(&mut self.state, State::Head);
        if piece.is_empty() {
          return Poll::Ready(Ok(None));
        }
        if was == State::Data {
          self.count(piece.len())?;
        }
        return Poll::Ready(Ok(Some(piece)));
      }
      // A boundary has no line break in it, so only the last one can begin a delimiter.
      let tail = self.frame.len().saturating_sub(delimiter.len() - 1);
      let start = (self.frame[tail..].iter())
        .rposition(|&byte| byte == b'\r')
        .map(|at| tail + at)
        .filter(|&at| delimiter.starts_with(&self.frame[at..]));
      let mut piece = std::mem::take(&mut self.frame);
      if let Some(start) = start {
        self.matched = piece.len() - start;
        piece.truncate(start);
      }
      if !piece.is_empty() {
        break piece;
      }
    };
    if self.state == State::Data {
      self.count(piece.len())?;
    }
    Poll::Ready(Ok(Some(piece)))
  }

  fn count(&mut self, len: usize) -> Result<(), MultipartError> {
    self.field = self.field.saturating_add(len as u64);
    if self.field > self.field_limit {
      return Err(MultipartError::FieldTooLarge {
        limit: self.field_limit,
        field: None,
      });
    }
    Ok(())
  }

  /// The headers behind a boundary, or `None` at the end of the form.
  fn poll_lines(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Head>, MultipartError>> {
    loop {
      if self.frame.is_empty() {
        ready!(self.poll_frame(cx))?;
      }
      let before = self.head.len();
      if before == 0
        && !self.frame.starts_with(b"-")
        && let Some(head) = Head::parse(&mut self.frame)?
      {
        return Poll::Ready(Ok(Some(self.start_field(head))));
      }
      let taken = (MAX_HEAD - before).min(self.frame.len());
      self.head.extend_from_slice(&self.frame[..taken]);
      if self.head.starts_with(b"--") {
        self.state = State::Done;
        self.finish(cx);
        return Poll::Ready(Ok(None));
      }
      // Parsed only once it is whole, so that tiny frames cannot make it cost more.
      let from = before.saturating_sub(3);
      if let Some(at) = memmem::find(&self.head[from..], b"\r\n\r\n") {
        self.frame.advance(from + at + 4 - before);
        self.head.truncate(from + at + 4);
        let head = Head::parse(&mut std::mem::take(&mut self.head).freeze())?;
        let head = head.ok_or(MultipartError::Malformed("invalid part headers"))?;
        return Poll::Ready(Ok(Some(self.start_field(head))));
      }
      if self.head.len() == MAX_HEAD {
        return Poll::Ready(Err(MultipartError::Malformed("part headers are too long")));
      }
      self.frame = Bytes::new();
    }
  }

  fn start_field(&mut self, head: Head) -> Head {
    self.state = State::Data;
    self.field = 0;
    head
  }

  /// Takes what has arrived behind the last boundary, so that the body ends as read.
  fn finish(&mut self, cx: &mut Context<'_>) {
    self.frame = Bytes::new();
    let source = self.source.get_mut().unwrap_or_else(|e| e.into_inner());
    for _ in 0..MAX_EPILOGUE {
      let Poll::Ready(Some(Ok(_))) = Pin::new(&mut source.body).poll_frame(cx) else {
        return;
      };
    }
  }

  /// Fills `frame` with the next data of the body.
  fn poll_frame(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), MultipartError>> {
    let source = self.source.get_mut().unwrap_or_else(|e| e.into_inner());
    loop {
      let data = match Pin::new(&mut source.body).poll_frame(cx) {
        Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
          Ok(data) if !data.is_empty() => data,
          _ => continue,
        },
        Poll::Ready(Some(Err(error))) => {
          return Poll::Ready(Err(MultipartError::Read(BodyReadError::from_boxed(error))));
        }
        Poll::Ready(None) => return Poll::Ready(Err(MultipartError::Incomplete)),
        Poll::Pending => {
          if let Some(meter) = &mut source.meter {
            let field = usize::try_from(self.field).unwrap_or(usize::MAX);
            let held = meter.finished.saturating_add(field.min(meter.cap));
            meter.intake.wait(cx, held).map_err(MultipartError::Read)?;
          }
          return Poll::Pending;
        }
      };
      self.received = self.received.saturating_add(data.len() as u64);
      if self.received > self.total_limit {
        return Poll::Ready(Err(MultipartError::BodyTooLarge {
          limit: self.total_limit,
        }));
      }
      if let Some(meter) = &mut source.meter {
        meter.intake.receive(data.len());
      }
      self.frame = data;
      return Poll::Ready(Ok(()));
    }
  }
}
