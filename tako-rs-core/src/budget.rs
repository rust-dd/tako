//! Memory that unfinished request bodies, WebSocket messages and the windows of QUIC connections
//! hold together: [`MemoryPool`] caps it for the process, and [`Budget`] puts another policy in
//! its place for bodies and messages.
//!
//! # Examples
//!
//! ```rust
//! use std::sync::Arc;
//! use tako::budget::MemoryPool;
//! use tako::router::Router;
//!
//! // Uploads get a pool of their own, so they cannot take the memory of the other routes.
//! let uploads = Arc::new(MemoryPool::new(64 << 20));
//! let mut files = Router::new();
//! files.memory_budget(uploads.clone());
//!
//! assert_eq!(uploads.held(), 0);
//! ```

use std::fmt;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

mod memory;

/// The environment variable that sizes [`MemoryPool::process`]: bytes (`536870912`), a size
/// (`512MiB`, `2Gi`), a share of the memory the process may use (`25%`), or `off`.
pub const MEMORY_BUDGET_ENV: &str = "TAKO_MEMORY_BUDGET";

/// The process pool's share of the memory the process may use, in percent.
const DEFAULT_PERCENT: u8 = 25;

/// Why a [`Budget`] refused memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
  /// Too much is held right now: a body gets a 503 with `Retry-After`, a WebSocket closes with
  /// 1013.
  Busy,
  /// More than one holder may ever have, so a retry cannot help: 413, or close code 1009.
  TooLarge,
}

/// Decides how much memory unfinished bodies and messages may hold. Set one with
/// [`Router::memory_budget`](crate::router::Router::memory_budget), or per request by putting a
/// [`MemoryBudget`] in its extensions.
///
/// # Examples
///
/// ```rust
/// use tako::budget::{Budget, MemoryPool, Refusal};
///
/// /// A tenant's own share, inside what the whole process may hold.
/// struct Tenant(MemoryPool);
///
/// impl Budget for Tenant {
///   fn reserve(&self, held: usize, more: usize) -> Result<(), Refusal> {
///     self.0.reserve(held, more)?;
///     MemoryPool::process()
///       .reserve(held, more)
///       .inspect_err(|_| self.0.release(more))
///   }
///
///   fn release(&self, bytes: usize) {
///     self.0.release(bytes);
///     MemoryPool::process().release(bytes);
///   }
/// }
/// ```
pub trait Budget: Send + Sync + 'static {
  /// Reserves `more` bytes for a holder that already has `held`.
  fn reserve(&self, held: usize, more: usize) -> Result<(), Refusal>;

  /// Takes back bytes that [`reserve`](Self::reserve) granted.
  fn release(&self, bytes: usize);
}

impl<B: Budget + ?Sized> Budget for Arc<B> {
  fn reserve(&self, held: usize, more: usize) -> Result<(), Refusal> {
    (**self).reserve(held, more)
  }

  fn release(&self, bytes: usize) {
    (**self).release(bytes);
  }
}

impl<B: Budget + ?Sized> Budget for &'static B {
  fn reserve(&self, held: usize, more: usize) -> Result<(), Refusal> {
    (**self).reserve(held, more)
  }

  fn release(&self, bytes: usize) {
    (**self).release(bytes);
  }
}

/// A fixed amount of memory to share. A holder may have at most as much as is still free, so
/// large holders are refused first and small ones still fit when many hold memory at once.
// On cache lines of its own, as every worker writes it.
#[repr(align(128))]
pub struct MemoryPool {
  limit: AtomicUsize,
  held: AtomicUsize,
  refused: AtomicU64,
}

impl MemoryPool {
  /// A pool of `bytes`, of which one holder gets at most half; `usize::MAX` never refuses.
  #[must_use]
  pub const fn new(bytes: usize) -> Self {
    Self {
      limit: AtomicUsize::new(bytes),
      held: AtomicUsize::new(0),
      refused: AtomicU64::new(0),
    }
  }

  /// A pool of `percent` of the memory the process may use: the container's limit or the
  /// machine's memory on Linux, and 4 GiB on other systems.
  #[must_use]
  pub fn percent_of_memory(percent: u8) -> Self {
    Self::new(memory::percent(percent))
  }

  /// The pool of every router without a [`Budget`] of its own, and of QUIC connections.
  /// [`MEMORY_BUDGET_ENV`] sizes it, and it holds 25% of the process's memory without that.
  #[must_use]
  pub fn process() -> &'static Self {
    static PROCESS: LazyLock<MemoryPool> = LazyLock::new(|| {
      let limit = memory::from_env().unwrap_or_else(|reason| {
        tracing::error!("{MEMORY_BUDGET_ENV} {reason}; the default size applies");
        None
      });
      MemoryPool::new(limit.unwrap_or_else(|| memory::percent(DEFAULT_PERCENT)))
    });
    &PROCESS
  }

  /// Changes the size at run time; what is already held stays.
  pub fn resize(&self, bytes: usize) {
    self.limit.store(bytes, Ordering::Relaxed);
  }

  #[must_use]
  pub fn limit(&self) -> usize {
    self.limit.load(Ordering::Relaxed)
  }

  /// Bytes held right now, for a readiness check or a gauge.
  #[must_use]
  pub fn held(&self) -> usize {
    self.held.load(Ordering::Relaxed)
  }

  /// How many holders were refused so far.
  #[must_use]
  pub fn refused(&self) -> u64 {
    self.refused.load(Ordering::Relaxed)
  }

  /// Reserves memory its holder can do without, such as a wider window: only what keeps half of
  /// the pool free, and a refusal is no event to count or log.
  #[doc(hidden)]
  pub fn reserve_spare(&self, held: usize, more: usize) -> bool {
    self.take(held, more, self.limit() / 2)
  }

  fn take(&self, held: usize, more: usize, limit: usize) -> bool {
    // Read first, so refusals under a flood do not take the line from other workers.
    if held.saturating_add(more) > limit.saturating_sub(self.held()) {
      return false;
    }
    let before = self.held.fetch_add(more, Ordering::Relaxed);
    let fits = before.saturating_add(more) <= limit;
    if !fits {
      self.release(more);
    }
    fits
  }

  #[cold]
  fn refuse(&self, wanted: usize, limit: usize) -> Refusal {
    let refused = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
    // Logged ever more rarely, so a flood cannot fill the log.
    if refused.is_power_of_two() {
      let held = self.held();
      tracing::warn!(
        refused,
        held,
        limit,
        "memory budget refused a body or message"
      );
    }
    if wanted > limit / 2 {
      Refusal::TooLarge
    } else {
      Refusal::Busy
    }
  }
}

impl Budget for MemoryPool {
  fn reserve(&self, held: usize, more: usize) -> Result<(), Refusal> {
    let limit = self.limit();
    if self.take(held, more, limit) {
      Ok(())
    } else {
      Err(self.refuse(held.saturating_add(more), limit))
    }
  }

  fn release(&self, bytes: usize) {
    self.held.fetch_sub(bytes, Ordering::Relaxed);
  }
}

impl fmt::Debug for MemoryPool {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("MemoryPool")
      .field("limit", &self.limit())
      .field("held", &self.held())
      .field("refused", &self.refused())
      .finish()
  }
}

/// Request extension that names the [`Budget`] of one request, in place of its router's.
#[derive(Clone)]
pub struct MemoryBudget(Arc<dyn Budget>);

impl MemoryBudget {
  pub fn new(budget: impl Budget) -> Self {
    Self(Arc::new(budget))
  }
}

impl Budget for MemoryBudget {
  fn reserve(&self, held: usize, more: usize) -> Result<(), Refusal> {
    self.0.reserve(held, more)
  }

  fn release(&self, bytes: usize) {
    self.0.release(bytes);
  }
}

impl fmt::Debug for MemoryBudget {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("MemoryBudget").finish_non_exhaustive()
  }
}

/// What one unfinished body or message holds of its budget; dropping it gives that back.
pub(crate) struct Lease {
  /// `None` stands for the process pool.
  budget: Option<MemoryBudget>,
  held: usize,
}

impl Lease {
  pub(crate) fn new(budget: Option<MemoryBudget>) -> Self {
    Self { budget, held: 0 }
  }

  /// Brings what is held to `bytes`; a refusal leaves it as it was.
  pub(crate) fn hold(&mut self, bytes: usize) -> Result<(), Refusal> {
    if bytes > self.held {
      self.budget().reserve(self.held, bytes - self.held)?;
    } else if bytes < self.held {
      self.budget().release(self.held - bytes);
    }
    self.held = bytes;
    Ok(())
  }

  fn budget(&self) -> &dyn Budget {
    match &self.budget {
      Some(budget) => &*budget.0,
      None => MemoryPool::process(),
    }
  }
}

impl Drop for Lease {
  fn drop(&mut self) {
    if self.held > 0 {
      self.budget().release(self.held);
    }
  }
}

/// Checks [`MEMORY_BUDGET_ENV`], so a server with a malformed value fails to start.
#[doc(hidden)]
pub fn check_env() -> Result<(), &'static str> {
  memory::from_env().map(drop)
}
