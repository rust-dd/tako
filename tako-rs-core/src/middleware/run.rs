//! [`Started`], what a chain started from some step on, and [`Run`], a hook around the rest.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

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
  pub(crate) fn ready(response: Response) -> Self {
    Self::Handler {
      future: HandlerFuture::sendable(std::future::ready(response)),
    }
  }

  /// What a request that ran out of time leaves behind.
  pub(crate) fn never() -> Self {
    Self::Handler {
      future: HandlerFuture::sendable(std::future::pending()),
    }
  }

  /// As one future of the mode's kind; a hook in a row after the first is boxed.
  pub(crate) fn erased(self) -> HandlerFuture<M::Kind> {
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
  /// The rest of a chain, then the `after` of each hook in front of it, innermost first.
  pub(crate) struct Run<M: Mode> {
    #[pin]
    pending: HandlerFuture<M::Kind>,
    entered: Entered<M>,
  }
}

impl<M: Mode> Run<M> {
  /// The entered hooks around `rest`.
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
    let unwinding = Unwinding(this.entered);
    let polled = 'chain: {
      let Poll::Ready(mut response) = this.pending.as_mut().poll(cx) else {
        break 'chain Poll::Pending;
      };
      while let Some((hook, carry)) = unwinding.0.pop() {
        // SAFETY: the carry was made by this hook's `before`, and is taken once.
        match unsafe { hook.after(carry, response) } {
          After::Ready(done) => response = done,
          After::Pending(future) => {
            // SAFETY: a mode's boxed futures are `Send` exactly when its kind is.
            this.pending.set(unsafe { HandlerFuture::erase(future) });
            let Poll::Ready(done) = this.pending.as_mut().poll(cx) else {
              break 'chain Poll::Pending;
            };
            response = done;
          }
        }
      }
      Poll::Ready(response)
    };
    std::mem::forget(unwinding);
    polled
  }
}

/// Ends the hooks while a panic passes them, so that they can tell it from a dropped request.
struct Unwinding<'a, M: Mode>(&'a mut Entered<M>);

impl<M: Mode> Drop for Unwinding<'_, M> {
  fn drop(&mut self) {
    self.0.discard();
  }
}

/// Hooks in a row one [`Run`] holds; the next one is boxed with the hooks after it.
const ROW: usize = 4;

/// The entered hooks, a row in their chain, and what each `after` awaits.
pub(crate) struct Entered<M: Mode> {
  chain: Arc<Chain<M>>,
  first: u32,
  /// How many of `carries` are set.
  len: u32,
  carries: [Carry; ROW],
}

impl<M: Mode> Entered<M> {
  pub(crate) fn new(chain: Arc<Chain<M>>, first: usize) -> Self {
    Self {
      chain,
      first: first as u32,
      len: 0,
      carries: [Carry::uninit(); ROW],
    }
  }

  /// The place in the chain after the last entered hook.
  pub(crate) fn next(&self) -> usize {
    (self.first + self.len) as usize
  }

  pub(crate) fn is_full(&self) -> bool {
    self.len as usize == ROW
  }

  /// Enters the hook at [`Self::next`], whose `before` gave `carry`.
  pub(crate) fn push(&mut self, carry: Carry) {
    self.carries[self.len as usize] = carry;
    self.len += 1;
  }

  /// The innermost hook left and its carry, which is then the caller's.
  fn pop(&mut self) -> Option<(&dyn ErasedHook<M>, Carry)> {
    self.len = self.len.checked_sub(1)?;
    let hook = (self.chain.steps.get(self.next()))
      .and_then(|step| step.hook_ref())
      .expect("an entered hook stays in its chain");
    Some((hook, self.carries[self.len as usize]))
  }
}

impl<M: Mode> Drop for Entered<M> {
  #[inline]
  fn drop(&mut self) {
    if self.len != 0 {
      self.discard();
    }
  }
}

impl<M: Mode> Entered<M> {
  /// The carries of a request whose `after`s will not run.
  #[cold]
  fn discard(&mut self) {
    while let Some((hook, carry)) = self.pop() {
      // SAFETY: the carry is used once, by `after` or here.
      unsafe { hook.discard(carry) };
    }
  }
}
