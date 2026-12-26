//! The write side of an HTTP/2 connection's socket.

use std::cell::Cell;
use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use tako_rs_proto::h2::conn::Output;
use tokio::io::AsyncWrite;

use crate::rt;
use crate::server_support::wire::MAX_IOV;

/// An output buffer that grew past this is freed rather than kept.
const LARGEST_OUTPUT: usize = 512 << 10;

thread_local! {
  static OUTPUT: Cell<Option<Output>> = const { Cell::new(None) };
}

/// This thread's output buffer. A connection holds it while it is polled, and longer only when
/// the socket did not take everything.
pub(super) fn take_output() -> Output {
  OUTPUT.take().unwrap_or_default()
}

/// Keeps an empty output for the next [`take_output`] on this thread, unless it already keeps
/// one at least as large.
pub(super) fn give_back_output(output: Output) {
  let kept = OUTPUT.take();
  let enough = kept
    .as_ref()
    .is_some_and(|kept| kept.capacity() >= output.capacity());
  OUTPUT.set(if enough || output.capacity() > LARGEST_OUTPUT {
    kept
  } else {
    Some(output)
  });
}

pub(super) struct Socket<S> {
  pub(super) io: S,
  /// Bytes were written since the last flush.
  unflushed: bool,
}

impl<S: AsyncWrite + Unpin> Socket<S> {
  pub(super) fn new(io: S) -> Self {
    Self {
      io,
      unflushed: false,
    }
  }

  pub(super) fn is_flushed(&self) -> bool {
    !self.unflushed
  }

  /// Writes and flushes what the socket takes now and waits for it to take the rest; `true` when
  /// some of `output` went out. `spent` is whether the task's budget is.
  pub(super) fn write(
    &mut self,
    output: &mut Output,
    spent: bool,
    cx: &mut Context<'_>,
  ) -> io::Result<bool> {
    let before = output.len();
    let flushed = rt::poll_past_budget(spent, cx, |cx| self.poll_flush(output, cx));
    if let Poll::Ready(result) = flushed {
      result?;
    }
    Ok(output.len() < before)
  }

  fn poll_flush(&mut self, output: &mut Output, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    while !output.is_empty() {
      // One buffer goes out with send(2): on Linux, writev(2) also passes through the VFS.
      let written = if let Some(bytes) = output.single() {
        ready!(Pin::new(&mut self.io).poll_write(cx, bytes))?
      } else {
        let mut slices = [IoSlice::new(&[]); MAX_IOV];
        let count = output.slices(&mut slices);
        ready!(Pin::new(&mut self.io).poll_write_vectored(cx, &slices[..count]))?
      };
      if written == 0 {
        return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
      }
      self.unflushed = true;
      output.advance(written);
    }
    if self.unflushed {
      ready!(Pin::new(&mut self.io).poll_flush(cx))?;
      self.unflushed = false;
    }
    Poll::Ready(Ok(()))
  }
}
