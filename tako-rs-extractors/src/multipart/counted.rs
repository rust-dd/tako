use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use futures_util::Stream;
use http_body_util::BodyDataStream;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::body::Intake;
use tako_rs_core::extractors::body::Terms;
use tako_rs_core::types::BoxError;
use tako_rs_core::types::Request;

/// How much of a body typed extraction keeps in memory, shared with the stream it reads.
pub(super) struct Kept {
  /// What the finished fields keep.
  finished: AtomicU64,
  /// Bytes since the last field ended; the parser reads ahead, so they may precede their field.
  current: AtomicU64,
  /// The most the field being read keeps.
  cap: AtomicU64,
}

impl Default for Kept {
  fn default() -> Self {
    Self {
      finished: AtomicU64::new(0),
      current: AtomicU64::new(0),
      cap: AtomicU64::new(u64::MAX),
    }
  }
}

impl Kept {
  /// Starts a field that keeps at most `cap` bytes; a longer one goes to disk whole.
  pub(super) fn begin(&self, cap: u64) {
    self.cap.store(cap, Ordering::Relaxed);
  }

  pub(super) fn end(&self) {
    let len = self.current.swap(0, Ordering::Relaxed);
    if len <= self.cap.swap(u64::MAX, Ordering::Relaxed) {
      self.finished.fetch_add(len, Ordering::Relaxed);
    }
  }

  fn held(&self) -> usize {
    let current = self.current.load(Ordering::Relaxed);
    let field = current.min(self.cap.load(Ordering::Relaxed));
    let held = self.finished.load(Ordering::Relaxed).saturating_add(field);
    usize::try_from(held).unwrap_or(usize::MAX)
  }
}

/// A request body whose kept bytes count toward the memory budget while the client is awaited.
pub(super) struct Counted<'a> {
  body: BodyDataStream<&'a mut TakoBody>,
  kept: Arc<Kept>,
  intake: Intake,
}

impl<'a> Counted<'a> {
  pub(super) fn new(req: &'a mut Request, kept: Arc<Kept>) -> Self {
    let intake = Intake::new(Terms::of(req.extensions()));
    Self {
      body: BodyDataStream::new(req.body_mut()),
      kept,
      intake,
    }
  }
}

impl Stream for Counted<'_> {
  type Item = Result<Bytes, BoxError>;

  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    let this = &mut *self;
    match Pin::new(&mut this.body).poll_next(cx) {
      Poll::Ready(Some(Ok(data))) => {
        this.intake.receive(data.len());
        (this.kept.current).fetch_add(data.len() as u64, Ordering::Relaxed);
        Poll::Ready(Some(Ok(data)))
      }
      Poll::Ready(end) => Poll::Ready(end),
      Poll::Pending => match this.intake.wait(cx, this.kept.held()) {
        Ok(()) => Poll::Pending,
        Err(refused) => Poll::Ready(Some(Err(refused.into()))),
      },
    }
  }
}
