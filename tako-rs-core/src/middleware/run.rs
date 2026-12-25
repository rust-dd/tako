//! [`Started`], what a chain started from some step on, and [`Run`], a hook around the rest.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use super::After;
use super::ErasedHook;
use super::hook::Carry;
use crate::handler::HandlerFuture;
use crate::router::Chain;
use crate::router::Mode;
use crate::types::Response;

pin_project_lite::pin_project! {
  /// A handler, a middleware or the full pipeline, or a hook around the rest of a chain.
  #[project = StartedProj]
  pub(crate) enum Started<M: Mode> {
    Handler { #[pin] future: HandlerFuture<M::Kind> },
    Boxed { #[pin] future: M::BoxFuture },
    Hooked { #[pin] run: Run<M> },
  }
}

impl<M: Mode> Future for Started<M> {
  type Output = Response;

  #[inline]
  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
    match self.project() {
      StartedProj::Handler { future } => future.poll(cx),
      StartedProj::Boxed { future } => future.poll(cx),
      StartedProj::Hooked { run } => run.poll(cx),
    }
  }
}

impl<M: Mode> Started<M> {
  /// As one future of the mode's kind; a hook in a row after the first is boxed.
  fn erased(self) -> HandlerFuture<M::Kind> {
    match self {
      Self::Handler { future } => future,
      // SAFETY: a mode's boxed futures, and so its runs, are `Send` exactly when its kind is.
      Self::Boxed { future } => unsafe { HandlerFuture::erase(future) },
      // SAFETY: as above.
      Self::Hooked { run } => unsafe { HandlerFuture::erase(run) },
    }
  }
}

pin_project_lite::pin_project! {
  /// The rest of a chain, then the `after` of the hook in front of it.
  pub(crate) struct Run<M: Mode> {
    #[pin]
    pending: HandlerFuture<M::Kind>,
    entered: Entered<M>,
  }
}

impl<M: Mode> Run<M> {
  /// The entered hook around `rest`.
  pub(crate) fn new(entered: Entered<M>, rest: Started<M>) -> Self {
    Self {
      pending: rest.erased(),
      entered,
    }
  }
}

impl<M: Mode> Future for Run<M> {
  type Output = Response;

  /// Out of line, so a `Started` without hooks polls as cheaply as the future it holds.
  #[inline(never)]
  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
    let mut this = self.project();
    let response = ready!(this.pending.as_mut().poll(cx));
    let carry = this.entered.carry;
    let Some(hook) = this.entered.take() else {
      return Poll::Ready(response);
    };
    // SAFETY: the carry was made by this hook's `before`, and is taken once.
    match unsafe { hook.after(carry, response) } {
      After::Ready(response) => Poll::Ready(response),
      After::Pending(future) => {
        // SAFETY: a mode's boxed futures are `Send` exactly when its kind is.
        this.pending.set(unsafe { HandlerFuture::erase(future) });
        this.pending.poll(cx)
      }
    }
  }
}

/// An entered hook, by its place in its chain, and what its `after` awaits.
pub(crate) struct Entered<M: Mode> {
  chain: Arc<Chain<M>>,
  /// `TAKEN` once the carry went to `after`.
  index: usize,
  carry: Carry,
}

const TAKEN: usize = usize::MAX;

impl<M: Mode> Entered<M> {
  /// The hook at `index` in `chain`, whose `before` gave `carry`.
  pub(crate) fn new(chain: Arc<Chain<M>>, index: usize, carry: Carry) -> Self {
    Self {
      chain,
      index,
      carry,
    }
  }

  /// The hook, the first time only: its carry is then the caller's.
  fn take(&mut self) -> Option<&dyn ErasedHook<M>> {
    let index = std::mem::replace(&mut self.index, TAKEN);
    (index != TAKEN).then(|| {
      (self.chain.steps.get(index))
        .and_then(|step| step.hook_ref())
        .expect("an entered hook stays in its chain")
    })
  }
}

impl<M: Mode> Drop for Entered<M> {
  #[inline]
  fn drop(&mut self) {
    if self.index != TAKEN {
      self.discard();
    }
  }
}

impl<M: Mode> Entered<M> {
  /// The carry of a request whose `after` will not run.
  #[cold]
  fn discard(&mut self) {
    let carry = self.carry;
    if let Some(hook) = self.take() {
      // SAFETY: the carry is used once, by `after` or here.
      unsafe { hook.discard(carry) };
    }
  }
}
