//! Timers and spawning on whichever runtime the calling thread runs, so the code that needs
//! them carries no runtime feature branches of its own.

use std::future::Future;
use std::future::poll_fn;
use std::pin::Pin;
use std::pin::pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

/// The duration passed before the work finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl std::fmt::Display for Elapsed {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("deadline elapsed")
  }
}

impl std::error::Error for Elapsed {}

#[cfg(feature = "compio")]
pub fn on_compio() -> bool {
  compio::runtime::Runtime::try_with_current(|_| ()).is_ok()
}

/// The current time on the caller's runtime clock: Tokio's, so paused test time holds, or
/// the system clock.
#[must_use]
pub fn now() -> Instant {
  #[cfg(feature = "compio")]
  if on_compio() {
    return Instant::now();
  }
  tokio::time::Instant::now().into_std()
}

/// `delay` after `from`, or decades after it when the clock cannot count that far.
#[must_use]
pub fn later(from: Instant, delay: Duration) -> Instant {
  from
    .checked_add(delay)
    .unwrap_or(from + Duration::from_secs(30 * 365 * 86_400))
}

/// Runs `future` to completion in the background.
pub fn spawn(future: impl Future<Output = ()> + Send + 'static) {
  #[cfg(feature = "compio")]
  if on_compio() {
    compio::runtime::spawn(future).detach();
    return;
  }
  tokio::spawn(future);
}

/// Like [`spawn`], but without a runtime, as in a `Drop` that comes after it, drops `future`.
pub fn spawn_from_drop(future: impl Future<Output = ()> + Send + 'static) {
  #[cfg(feature = "compio")]
  if on_compio() {
    compio::runtime::spawn(future).detach();
    return;
  }
  if let Ok(runtime) = tokio::runtime::Handle::try_current() {
    runtime.spawn(future);
  }
}

thread_local! {
  static WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the calling thread as a thread-per-core worker, where [`spawn_local`] works.
pub fn enter_worker() {
  WORKER.with(|worker| worker.set(true));
}

/// The calling thread cannot run a `!Send` task: it is not a thread-per-core worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotLocal;

impl std::fmt::Display for NotLocal {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("not on a thread-per-core worker")
  }
}

impl std::error::Error for NotLocal {}

/// Runs `future` in the background on this thread: a compio thread, or a thread-per-core Tokio
/// worker, which runs a `LocalSet`. Any other thread returns [`NotLocal`].
pub fn spawn_local(future: impl Future<Output = ()> + 'static) -> Result<(), NotLocal> {
  #[cfg(feature = "compio")]
  if on_compio() {
    compio::runtime::spawn(future).detach();
    return Ok(());
  }
  if !WORKER.with(std::cell::Cell::get) {
    return Err(NotLocal);
  }
  tokio::task::spawn_local(future);
  Ok(())
}

/// A timer on the caller's runtime; once over, it stays ready. It is `Send`, but one made on a
/// compio thread panics when it is polled or dropped on another thread.
pub struct Sleep(Inner);

enum Inner {
  Tokio(Pin<Box<tokio::time::Sleep>>),
  #[cfg(feature = "compio")]
  Compio(send_wrapper::SendWrapper<CompioTimer>),
}

/// `None` once it is over, since compio's timer must not be polled again.
#[cfg(feature = "compio")]
type CompioTimer = Option<Pin<Box<dyn Future<Output = ()>>>>;

#[cfg(feature = "compio")]
fn poll_compio(timer: &mut CompioTimer, cx: &mut Context<'_>) -> Poll<()> {
  if let Some(running) = timer {
    std::task::ready!(running.as_mut().poll(cx));
    *timer = None;
  }
  Poll::Ready(())
}

#[must_use]
pub fn sleep(duration: Duration) -> Sleep {
  #[cfg(feature = "compio")]
  if on_compio() {
    return sleep_until(later(Instant::now(), duration));
  }
  Sleep(Inner::Tokio(Box::pin(tokio::time::sleep(duration))))
}

#[must_use]
pub fn sleep_until(deadline: Instant) -> Sleep {
  #[cfg(feature = "compio")]
  if on_compio() {
    let timer: CompioTimer = Some(Box::pin(compio::time::sleep_until(deadline)));
    return Sleep(Inner::Compio(send_wrapper::SendWrapper::new(timer)));
  }
  Sleep(Inner::Tokio(Box::pin(tokio::time::sleep_until(
    deadline.into(),
  ))))
}

impl Sleep {
  /// Moves the deadline; a compio timer cannot move, so a new one replaces it.
  pub fn reset(&mut self, deadline: Instant) {
    match &mut self.0 {
      Inner::Tokio(sleep) => sleep.as_mut().reset(deadline.into()),
      #[cfg(feature = "compio")]
      Inner::Compio(_) => *self = sleep_until(deadline),
    }
  }

  /// Polls the timer as a deadline on other work, which may have used up the task's budget:
  /// Tokio's timers never elapse without one.
  #[doc(hidden)]
  pub fn poll_deadline(&mut self, cx: &mut Context<'_>) -> Poll<()> {
    match &mut self.0 {
      Inner::Tokio(sleep) => {
        Pin::new(&mut tokio::task::coop::unconstrained(sleep.as_mut())).poll(cx)
      }
      #[cfg(feature = "compio")]
      Inner::Compio(timer) => poll_compio(timer, cx),
    }
  }
}

impl Future for Sleep {
  type Output = ();

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    match &mut self.get_mut().0 {
      Inner::Tokio(sleep) => sleep.as_mut().poll(cx),
      #[cfg(feature = "compio")]
      Inner::Compio(timer) => poll_compio(timer, cx),
    }
  }
}

/// Whether the task used up its budget in this poll, so Tokio's resources answer `Pending` until
/// the next one. Compio's tasks have no budget.
#[must_use]
pub fn is_spent() -> bool {
  !tokio::task::coop::has_budget_remaining()
}

/// Calls `poll` without the task's budget if that is `spent`: a connection must read and write
/// even when a handler in its task uses up the budget on every poll.
#[inline]
pub fn poll_past_budget<T>(
  spent: bool,
  cx: &mut Context<'_>,
  mut poll: impl FnMut(&mut Context<'_>) -> Poll<T>,
) -> Poll<T> {
  #[cold]
  fn past_budget<T>(
    cx: &mut Context<'_>,
    poll: &mut dyn FnMut(&mut Context<'_>) -> Poll<T>,
  ) -> Poll<T> {
    pin!(tokio::task::coop::unconstrained(poll_fn(poll))).poll(cx)
  }
  if spent {
    past_budget(cx, &mut poll)
  } else {
    poll(cx)
  }
}

pin_project_lite::pin_project! {
  /// The output of `future`, or [`Elapsed`] when `duration` passes first.
  pub struct Timeout<F> {
    #[pin]
    future: F,
    sleep: Sleep,
  }
}

/// A plain future rather than an `async fn`, which would hold `future` twice.
pub fn timeout<F: Future>(duration: Duration, future: F) -> Timeout<F> {
  Timeout {
    future,
    sleep: sleep(duration),
  }
}

impl<F: Future> Future for Timeout<F> {
  type Output = Result<F::Output, Elapsed>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.project();
    if let Poll::Ready(output) = this.future.poll(cx) {
      return Poll::Ready(Ok(output));
    }
    this.sleep.poll_deadline(cx).map(|()| Err(Elapsed))
  }
}

/// Runs `work` on the runtime's blocking pool; `None` when it panicked.
pub async fn spawn_blocking<T, F>(work: F) -> Option<T>
where
  F: FnOnce() -> T + Send + 'static,
  T: Send + 'static,
{
  #[cfg(feature = "compio")]
  if on_compio() {
    // Compio's handle stays on its runtime thread, so the wrapper keeps callers `Send`.
    return send_wrapper::SendWrapper::new(compio::runtime::spawn_blocking(work))
      .await
      .ok();
  }
  tokio::task::spawn_blocking(work).await.ok()
}
