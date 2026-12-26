//! Middleware chains and state handles kept per thread, so a request clones handles only its
//! own core uses instead of reference counts every core shares.

use std::cell::OnceCell;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use thread_local::ThreadLocal;

use super::Mode;
use crate::extractors::Entries;
use crate::handler::BoxHandler;
use crate::middleware::Step;
use crate::router_state::RouterState;

/// The middleware a request runs through, in order, then the endpoint, if the chain has one.
pub(crate) struct Chain<M: Mode> {
  pub(crate) steps: Vec<Step<M>>,
  pub(crate) endpoint: Option<BoxHandler<M>>,
  /// The request entries any step reads.
  pub(crate) entries: Entries,
}

impl<M: Mode> Chain<M> {
  pub(crate) fn new(steps: Vec<Step<M>>, endpoint: Option<BoxHandler<M>>) -> Self {
    let entries = (steps.iter()).fold(Entries::NONE, |all, step| all.union(step.entries()));
    Self {
      steps,
      endpoint,
      entries,
    }
  }
}

/// Counts changes to a middleware list, so per-thread copies know when they are stale.
#[derive(Default)]
pub(crate) struct Version(AtomicUsize);

impl Version {
  /// Call after the change is stored, so a reader that sees the new count sees the change.
  pub(crate) fn bump(&self) {
    self.0.fetch_add(1, Ordering::Release);
  }

  pub(crate) fn get(&self) -> usize {
    self.0.load(Ordering::Acquire)
  }
}

/// What a router or a route keeps for each thread. `ThreadLocal` stores the slots of
/// neighbouring threads side by side; the alignment keeps each borrow flag on its own line.
#[repr(align(128))]
struct Slot<M: Mode, K> {
  /// The chain and the versions it was built from.
  chain: RefCell<Option<(K, Arc<Chain<M>>)>>,
  /// A handle to the state requests read.
  state: OnceCell<Arc<RouterState>>,
}

/// Per-thread copies of a chain, rebuilt once the versions it was built from change, and of a
/// state handle.
pub(crate) struct PerThread<M: Mode, K: Send> {
  slots: ThreadLocal<Slot<M, K>>,
}

impl<M: Mode, K: Copy + PartialEq + Send> PerThread<M, K> {
  pub(crate) fn new() -> Self {
    Self {
      slots: ThreadLocal::new(),
    }
  }

  fn slot(&self) -> &Slot<M, K> {
    self.slots.get_or(|| Slot {
      chain: RefCell::new(None),
      state: OnceCell::new(),
    })
  }

  /// This thread's chain for `key`; `build` makes a new one when the cached chain is older.
  pub(crate) fn chain(&self, key: K, build: impl FnOnce() -> Chain<M>) -> Arc<Chain<M>> {
    let mut slot = self.slot().chain.borrow_mut();
    if let Some((cached, chain)) = slot.as_ref()
      && *cached == key
    {
      return Arc::clone(chain);
    }
    let chain = Arc::new(build());
    *slot = Some((key, Arc::clone(&chain)));
    chain
  }

  /// This thread's handle to `state`, which forwards to it.
  pub(crate) fn state(&self, state: &Arc<RouterState>) -> &Arc<RouterState> {
    (self.slot().state).get_or_init(|| Arc::new(RouterState::forwarding(Arc::clone(state))))
  }
}
