use std::ops::Deref;
use std::sync::Arc;

use futures_util::future::AbortHandle;
use parking_lot::Mutex;
use tokio::sync::Notify;

#[cfg(all(test, feature = "ws"))]
mod tests;

/// Owns upgraded sessions and aborts them on drop.
#[derive(Default)]
pub struct UpgradeSupervisor {
  registry: UpgradeRegistry,
}

/// Registers upgraded sessions with their server's shutdown lifecycle.
#[derive(Clone, Default)]
pub struct UpgradeRegistry(Arc<Handle>);

/// One counted handle on the registry: clones of a [`UpgradeRegistry::worker_handle`] count here.
#[derive(Default)]
struct Handle(Arc<Inner>);

impl Deref for Handle {
  type Target = Inner;

  fn deref(&self) -> &Inner {
    &self.0
  }
}

#[derive(Default)]
struct Inner {
  state: Mutex<State>,
  stopping: Notify,
  drained: Notify,
}

#[derive(Default)]
struct State {
  stopping: bool,
  tasks: Vec<Option<AbortHandle>>,
  #[cfg(feature = "ws")]
  free: Vec<usize>,
  active: usize,
}

impl UpgradeSupervisor {
  pub fn new(registry: UpgradeRegistry) -> Self {
    Self { registry }
  }

  pub fn registry(&self) -> UpgradeRegistry {
    self.registry.clone()
  }

  /// Rejects new sessions and asks existing sessions to close gracefully.
  pub fn trigger(&self) {
    self.registry.0.state.lock().stopping = true;
    self.registry.0.stopping.notify_waiters();
  }

  /// Cancels sessions on their next poll; [`Self::join`] waits for socket cleanup.
  pub fn abort(&self) {
    self.trigger();
    let tasks = self
      .registry
      .0
      .state
      .lock()
      .tasks
      .iter()
      .flatten()
      .cloned()
      .collect::<Vec<_>>();

    for task in tasks {
      task.abort();
    }
  }

  pub async fn join(&self) {
    self.registry.join().await;
  }
}

impl Drop for UpgradeSupervisor {
  fn drop(&mut self) {
    self.abort();
  }
}

impl UpgradeRegistry {
  /// The same registry under a count of its own, for one worker's connections, whose clones
  /// would otherwise all count on the one every worker shares.
  #[must_use]
  pub fn worker_handle(&self) -> Self {
    Self(Arc::new(Handle(Arc::clone(&self.0.0))))
  }

  /// Waits until all registered session futures have been dropped.
  pub async fn join(&self) {
    loop {
      let notified = self.0.drained.notified();
      tokio::pin!(notified);
      notified.as_mut().enable();

      if self.0.state.lock().active == 0 {
        return;
      }

      notified.await;
    }
  }

  #[cfg(feature = "ws")]
  pub(crate) fn register(&self) -> Option<UpgradeSession> {
    let mut state = self.0.state.lock();
    if state.stopping {
      return None;
    }

    let (handle, registration) = AbortHandle::new_pair();
    let slot = if let Some(slot) = state.free.pop() {
      state.tasks[slot] = Some(handle);
      slot
    } else {
      state.tasks.push(Some(handle));
      state.tasks.len() - 1
    };
    state.active += 1;

    Some(UpgradeSession {
      registry: self.clone(),
      slot,
      registration: Some(registration),
    })
  }

  #[cfg(feature = "ws")]
  pub(crate) async fn stopping(&self) {
    loop {
      let notified = self.0.stopping.notified();
      tokio::pin!(notified);
      notified.as_mut().enable();

      if self.0.state.lock().stopping {
        return;
      }

      notified.await;
    }
  }
}

#[cfg(feature = "ws")]
pub(crate) struct UpgradeSession {
  registry: UpgradeRegistry,
  slot: usize,
  registration: Option<futures_util::future::AbortRegistration>,
}

#[cfg(feature = "ws")]
impl UpgradeSession {
  pub(crate) fn registry(&self) -> UpgradeRegistry {
    self.registry.clone()
  }

  pub(crate) async fn run(mut self, future: impl std::future::Future<Output = ()>) {
    let registration = self.registration.take().expect("session runs once");
    let _ = futures_util::future::Abortable::new(future, registration).await;
  }
}

#[cfg(feature = "ws")]
impl Drop for UpgradeSession {
  fn drop(&mut self) {
    let mut state = self.registry.0.state.lock();
    state.tasks[self.slot] = None;
    state.free.push(self.slot);
    state.active -= 1;

    if state.active == 0 {
      self.registry.0.drained.notify_waiters();
    }
  }
}
