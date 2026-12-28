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
use http::StatusCode;
use pin_project_lite::pin_project;
use quinn_proto::StreamId;
use tako_rs_core::body::TakoBody;
use tako_rs_core::types::Response;

use crate::quic::guard;

/// Where a request's handler future lives; emptied, it serves a later request.
type Slot<F> = Pin<Box<Option<F>>>;

/// Empty slots a driver keeps for its next requests.
const SPARE_SLOTS: usize = 64;

const HANDLER: &str = "HTTP/3 request handler";

/// Request handlers of every connection on one driver: most finish on their first poll, inline,
/// and give their slot back; the rest wait here, each woken on its own.
pub(super) struct Handlers<F> {
  running: FuturesUnordered<Tagged<F>>,
  spare: Vec<Slot<F>>,
}

/// A handler that ended, by connection and stream; `Err` if it was aborted.
pub(super) type Finished = (usize, StreamId, Result<Response, Aborted>);

pub(super) enum Started {
  Done(Response),
  Running(AbortHandle),
}

impl<F: Future<Output = Response>> Handlers<F> {
  pub(super) fn new() -> Self {
    Self {
      running: FuturesUnordered::new(),
      spare: Vec::new(),
    }
  }

  /// Makes the handler future and polls it once; one that does not finish keeps running under
  /// `(conn, id)`.
  pub(super) fn start(
    &mut self,
    conn: usize,
    id: StreamId,
    make: impl FnOnce() -> F,
    cx: &mut Context<'_>,
  ) -> Started {
    let mut slot = self.spare.pop().unwrap_or_else(|| Box::pin(None));
    let polled = guard::catch(HANDLER, || {
      slot.set(Some(make()));
      slot
        .as_mut()
        .as_pin_mut()
        .map_or(Poll::Pending, |future| future.poll(cx))
    });
    let response = match polled {
      Ok(Poll::Pending) => {
        let (handle, registration) = AbortHandle::new_pair();
        self.running.push(Tagged {
          conn,
          id,
          future: Abortable::new(Running(slot), registration),
        });
        return Started::Running(handle);
      }
      Ok(Poll::Ready(response)) => response,
      Err(guard::Panicked) => internal_error(),
    };
    slot.set(None);
    if self.spare.len() < SPARE_SLOTS {
      self.spare.push(slot);
    }
    Started::Done(response)
  }

  pub(super) fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Finished>> {
    self.running.poll_next_unpin(cx)
  }
}

/// The answer of a handler that panicked.
fn internal_error() -> Response {
  let mut response = Response::new(TakoBody::empty());
  *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
  response
}

struct Running<F>(Slot<F>);

impl<F: Future<Output = Response>> Future for Running<F> {
  type Output = Response;

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
    match self.0.as_mut().as_pin_mut() {
      Some(future) => guard::poll(HANDLER, future, cx)
        .map(|answer| answer.unwrap_or_else(|guard::Panicked| internal_error())),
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

impl<F: Future<Output = Response>> Future for Tagged<F> {
  type Output = Finished;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.project();
    let output = ready!(this.future.poll(cx));
    Poll::Ready((*this.conn, *this.id, output))
  }
}
