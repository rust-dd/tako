use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use futures_util::StreamExt;
use futures_util::future::AbortHandle;
use futures_util::future::Abortable;
use futures_util::future::Aborted;
use futures_util::stream::FuturesUnordered;
use pin_project_lite::pin_project;
use quinn_proto::StreamId;

/// Where a request's handler future lives; emptied, it serves a later request.
type Slot<F> = Pin<Box<Option<F>>>;

/// Empty slots a driver keeps for its next requests.
const SPARE_SLOTS: usize = 64;

/// Request handlers of every connection on one driver: most finish on their first poll, inline,
/// and give their slot back; the rest wait here, each woken on its own.
pub(super) struct Handlers<F> {
  running: FuturesUnordered<Tagged<F>>,
  spare: Vec<Slot<F>>,
}

/// A handler that ended, by connection and stream; `Err` if it was aborted.
pub(super) type Finished<O> = (usize, StreamId, Result<O, Aborted>);

pub(super) enum Started<O> {
  Done(O),
  Running(AbortHandle),
}

impl<F: Future> Handlers<F> {
  pub(super) fn new() -> Self {
    Self {
      running: FuturesUnordered::new(),
      spare: Vec::new(),
    }
  }

  /// Polls `future` once; one that does not finish keeps running under `(conn, id)`.
  pub(super) fn start(
    &mut self,
    conn: usize,
    id: StreamId,
    future: F,
    cx: &mut Context<'_>,
  ) -> Started<F::Output> {
    let mut slot = self.spare.pop().unwrap_or_else(|| Box::pin(None));
    slot.set(Some(future));
    if let Some(future) = slot.as_mut().as_pin_mut()
      && let Poll::Ready(output) = future.poll(cx)
    {
      slot.set(None);
      if self.spare.len() < SPARE_SLOTS {
        self.spare.push(slot);
      }
      return Started::Done(output);
    }
    let (handle, registration) = AbortHandle::new_pair();
    self.running.push(Tagged {
      conn,
      id,
      future: Abortable::new(Running(slot), registration),
    });
    Started::Running(handle)
  }

  pub(super) fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Finished<F::Output>>> {
    self.running.poll_next_unpin(cx)
  }
}

struct Running<F>(Slot<F>);

impl<F: Future> Future for Running<F> {
  type Output = F::Output;

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
    match self.0.as_mut().as_pin_mut() {
      Some(future) => future.poll(cx),
      None => Poll::Pending,
    }
  }
}

pin_project! {
  struct Tagged<F> {
    conn: usize,
    id: StreamId,
    #[pin]
    future: Abortable<Running<F>>,
  }
}

impl<F: Future> Future for Tagged<F> {
  type Output = Finished<F::Output>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.project();
    let output = ready!(this.future.poll(cx));
    Poll::Ready((*this.conn, *this.id, output))
  }
}
