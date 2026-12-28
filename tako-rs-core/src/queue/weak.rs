use std::sync::Arc;
use std::sync::Weak;

use super::Queue;
use super::lifecycle::QueueOwner;
use super::runtime::QueueInner;

/// A [`Queue`] that this does not keep running, for example for a handler that pushes to its own
/// queue.
#[derive(Clone)]
pub struct WeakQueue {
  inner: Weak<QueueInner>,
  owner: Weak<QueueOwner>,
}

impl WeakQueue {
  /// The queue, unless its last clone and its workers are gone.
  pub fn upgrade(&self) -> Option<Queue> {
    let inner = self.inner.upgrade()?;
    // Without an owner, only a `QueueHandle` keeps the workers, and a new owner changes nothing.
    let owner =
      (self.owner.upgrade()).unwrap_or_else(|| Arc::new(QueueOwner(Weak::clone(&self.inner))));
    Some(Queue { inner, owner })
  }
}

impl std::fmt::Debug for WeakQueue {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("WeakQueue").finish_non_exhaustive()
  }
}

impl Queue {
  /// A reference that lets the queue stop once its last clone is dropped.
  pub fn downgrade(&self) -> WeakQueue {
    WeakQueue {
      inner: Arc::downgrade(&self.inner),
      owner: Arc::downgrade(&self.owner),
    }
  }
}
