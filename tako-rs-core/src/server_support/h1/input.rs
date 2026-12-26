use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use super::Driver;
use super::buffers;
use crate::types::Request;
use crate::types::Response;

/// Whether the connection reads on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Input {
  Wanted,
  Paused,
  Closed,
}

impl<S, M, F> Driver<S, M, F>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  pub(super) fn want_input(&mut self, wanted: bool) {
    if self.input != Input::Closed {
      self.input = if wanted { Input::Wanted } else { Input::Paused };
    }
  }

  /// Whether to read on while a request is in flight, which is how a client that left is
  /// noticed; pipelined requests are kept within one buffer.
  pub(super) fn watches_client(&self) -> bool {
    self.input == Input::Paused
      && self.upload.is_done()
      && self.read.len() <= buffers::BUFFER / 2
      && (self.exchange.as_ref()).is_some_and(|exchange| !exchange.upgrading)
  }

  /// Reads once; `watching` when nothing but the client leaving is waited for.
  pub(super) fn poll_fill(&mut self, cx: &mut Context<'_>, watching: bool) -> Poll<io::Result<()>> {
    let Some(io) = &mut self.io else {
      return Poll::Pending;
    };
    let unused = if self.exchange.is_some() {
      buffers::make_body_room(&mut self.read, self.upload.next_read()) && self.read.is_empty()
    } else {
      buffers::make_head_room(&mut self.read, self.limits.max_head_len);
      false
    };
    let read = tokio_util::io::poll_read_buf(Pin::new(io), cx, &mut self.read);
    if unused && read.is_pending() {
      buffers::give_back(&mut self.read);
    }
    match ready!(read) {
      Ok(0) => self.input = Input::Closed,
      Ok(_) => {}
      // A TLS client that closed without a `close_notify`.
      Err(error) if watching && error.kind() == io::ErrorKind::UnexpectedEof => {
        self.input = Input::Closed;
      }
      Err(error) => return Poll::Ready(Err(error)),
    }
    Poll::Ready(Ok(()))
  }

  /// Gives back the buffers a waiting connection does not need: each one once it is empty.
  pub(super) fn release_buffers(&mut self) {
    self.output.release();
    // The rest of a block whose pieces the handler still holds is free to keep, and filled next.
    if self.read.is_empty() && (self.upload.is_done() || !buffers::is_pinned(&mut self.read)) {
      buffers::give_back(&mut self.read);
    }
  }
}
