//! Bodies that report their end.

use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use http_body::Body;
use http_body::Frame;

use super::TakoBody;
use crate::server_support::guard;
use crate::types::BoxError;

/// How a body ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BodyOutcome {
  /// All of it was taken.
  Complete,
  /// It returned an error or panicked.
  Failed,
  /// It was dropped before its end, as when the client leaves.
  Dropped,
}

impl BodyOutcome {
  /// `complete`, `failed` or `dropped`, as logs and metrics name it.
  #[must_use]
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Complete => "complete",
      Self::Failed => "failed",
      Self::Dropped => "dropped",
    }
  }
}

/// The end of a body, as [`TakoBody::on_end`] reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BodyEnd {
  /// The data taken from it, without trailers.
  pub bytes: u64,
  pub outcome: BodyOutcome,
}

pub(super) struct Watched {
  pub(super) body: TakoBody,
  bytes: u64,
  /// Set while the body runs, so that its drop can tell a panic from a client that left.
  polling: bool,
  report: Option<Box<dyn FnOnce(BodyEnd) + Send>>,
}

impl Watched {
  pub(super) fn new(body: TakoBody, report: impl FnOnce(BodyEnd) + Send + 'static) -> Self {
    Self {
      body,
      bytes: 0,
      polling: false,
      report: Some(Box::new(report)),
    }
  }

  fn end(&mut self, outcome: BodyOutcome) {
    if let Some(report) = self.report.take() {
      let bytes = self.bytes;
      let _ = guard::catch("a body observer", || report(BodyEnd { bytes, outcome }));
    }
  }

  /// [`TakoBody::poll_send_file`] of the body inside.
  pub(super) fn poll_send_file(
    &mut self,
    max: usize,
    send: impl FnOnce(&std::fs::File, u64, usize) -> Poll<Option<usize>>,
  ) -> Poll<Option<usize>> {
    let sent = self.body.poll_send_file(max, send);
    if let Poll::Ready(Some(sent)) = sent {
      self.bytes += sent as u64;
      if self.body.unsent_file() == Some(0) {
        self.end(BodyOutcome::Complete);
      }
    }
    sent
  }

  pub(super) fn poll_frame(
    &mut self,
    cx: &mut Context<'_>,
  ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
    self.polling = true;
    let frame = Pin::new(&mut self.body).poll_frame(cx);
    self.polling = false;
    let Poll::Ready(frame) = frame else {
      return Poll::Pending;
    };
    match &frame {
      None => self.end(BodyOutcome::Complete),
      Some(Err(_)) => self.end(BodyOutcome::Failed),
      Some(Ok(frame)) => {
        self.bytes += frame.data_ref().map_or(0, |data| data.len() as u64);
        // A connection may ask no more of a body that says so, nor after trailers.
        if frame.is_trailers() || self.body.is_end_stream() {
          self.end(BodyOutcome::Complete);
        }
      }
    }
    Poll::Ready(frame)
  }
}

impl Drop for Watched {
  fn drop(&mut self) {
    self.end(if self.polling {
      BodyOutcome::Failed
    } else {
      BodyOutcome::Dropped
    });
  }
}
