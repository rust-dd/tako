//! Runs a connection's handler, writes its output once per wake-up and closes the connection.

use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;
use std::time::Duration;

use super::CloseCode;
use super::heartbeat::End;
use super::heartbeat::Heartbeat;
use super::runtime::Sleep;
use super::runtime::sleep;
use super::socket::Core;
use crate::router::Locality;
use crate::rt;
use crate::server_support::Linger;
use crate::server_support::Watch;
use crate::server_support::guard;

// A peer that stops reading cannot keep a closing connection's task alive longer than this.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
  Running,
  Detached,
  Closing,
  Done,
}

pub(crate) struct Driver<L: Locality, F> {
  shared: L::Cell<Core>,
  handler: Option<Pin<Box<F>>>,
  lifetime: Option<Sleep>,
  heartbeat: Option<Heartbeat>,
  shutdown: Option<Watch>,
  close_timer: Option<Sleep>,
  linger: Option<Linger>,
  phase: Phase,
}

impl<L: Locality, F: Future<Output = ()>> Driver<L, F> {
  pub(crate) fn new(shared: L::Cell<Core>, handler: F, max_lifetime: Option<Duration>) -> Self {
    let keep_alive = L::lock(&shared).keep_alive();
    Self {
      shared,
      handler: Some(Box::pin(handler)),
      lifetime: max_lifetime.map(sleep),
      heartbeat: keep_alive.map(Heartbeat::new),
      shutdown: None,
      close_timer: None,
      linger: None,
      phase: Phase::Running,
    }
  }

  pub(crate) fn with_shutdown(mut self, shutdown: Option<Watch>) -> Self {
    self.shutdown = shutdown;
    self
  }

  fn close(&mut self, code: CloseCode) {
    self.handler = None;
    {
      let mut core = L::lock(&self.shared);
      core.close_if_open(code);
      core.finished = true;
      core.wake_waiting();
    }
    self.close_timer = Some(sleep(CLOSE_TIMEOUT));
    self.phase = Phase::Closing;
  }

  fn lifetime_over(&mut self, cx: &mut Context<'_>) -> bool {
    self
      .lifetime
      .as_mut()
      .is_some_and(|lifetime| lifetime.poll_deadline(cx).is_ready())
      || self
        .shutdown
        .as_mut()
        .is_some_and(|shutdown| shutdown.triggered(cx))
  }

  fn peer_is_gone(&mut self, cx: &mut Context<'_>) -> bool {
    let Some(heartbeat) = &mut self.heartbeat else {
      return false;
    };
    let Poll::Ready(end) = heartbeat.poll::<L>(&self.shared, cx) else {
      return false;
    };
    self.heartbeat = None;
    end == End::Silent
  }

  fn poll_handler(&mut self, cx: &mut Context<'_>) -> Poll<()> {
    let Some(handler) = self.handler.as_mut() else {
      self.phase = Phase::Detached;
      return Poll::Ready(());
    };
    L::lock(&self.shared).owner.enter();
    let result = guard::poll("WebSocket handler", handler.as_mut(), cx);
    {
      let mut core = L::lock(&self.shared);
      core.owner.leave();
      let _ = rt::poll_past_budget(rt::is_spent(), cx, |cx| core.poll_write_out(cx));
    }
    match result {
      Poll::Pending => return Poll::Pending,
      Poll::Ready(Ok(())) => {
        self.handler = None;
        self.phase = Phase::Detached;
      }
      Poll::Ready(Err(_)) => self.close(CloseCode::INTERNAL),
    }
    Poll::Ready(())
  }

  fn poll_detached(&mut self, cx: &mut Context<'_>) -> Poll<()> {
    {
      let mut core = L::lock(&self.shared);
      if core.handles > 0 {
        core.driver = Some(cx.waker().clone());
        return Poll::Pending;
      }
    }
    self.close(CloseCode::NORMAL);
    Poll::Ready(())
  }

  fn poll_closing(&mut self, cx: &mut Context<'_>) -> Poll<()> {
    if self
      .close_timer
      .as_mut()
      .is_none_or(|timer| timer.poll_deadline(cx).is_ready())
    {
      self.phase = Phase::Done;
      return Poll::Ready(());
    }
    let mut core = L::lock(&self.shared);
    if self.linger.is_none() && ready!(core.poll_write_out(cx)).is_ok() {
      self.linger = Some(core.linger());
    }
    if let Some(linger) = &mut self.linger {
      ready!(core.poll_finish(linger, cx));
    }
    drop(core);
    self.phase = Phase::Done;
    Poll::Ready(())
  }
}

impl<L: Locality, F: Future<Output = ()>> Future for Driver<L, F> {
  type Output = ();

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    let this = &mut *self;
    loop {
      if matches!(this.phase, Phase::Running | Phase::Detached)
        && (this.lifetime_over(cx) || this.peer_is_gone(cx))
      {
        this.close(CloseCode::GOING_AWAY);
      }
      let step = match this.phase {
        Phase::Running => this.poll_handler(cx),
        Phase::Detached => this.poll_detached(cx),
        Phase::Closing => this.poll_closing(cx),
        Phase::Done => return Poll::Ready(()),
      };
      if step.is_pending() {
        return Poll::Pending;
      }
    }
  }
}

#[cfg(test)]
mod tests;

impl<L: Locality, F> Drop for Driver<L, F> {
  fn drop(&mut self) {
    L::lock(&self.shared).terminate();
  }
}
