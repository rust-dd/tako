//! Process-global state with one slot per type; prefer
//! [`Router::with_state`](crate::router::Router::with_state) for router-scoped values.
//!
//! # Examples
//!
//! ```rust
//! use tako::state::{get_or_init_state, get_state};
//!
//! #[derive(Clone, Debug, PartialEq)]
//! struct DatabaseConfig {
//!     url: String,
//!     max_connections: u32,
//! }
//!
//! // Store configuration by type
//! let config = DatabaseConfig {
//!     url: "postgresql://localhost/mydb".to_string(),
//!     max_connections: 10,
//! };
//! get_or_init_state(|| config.clone());
//!
//! // Retrieve configuration by type
//! let retrieved: Option<std::sync::Arc<DatabaseConfig>> = get_state::<DatabaseConfig>();
//! assert_eq!(retrieved.as_ref().map(|c| &**c), Some(&config));
//! ```

use std::any::Any;
use std::any::TypeId;
use std::cell::RefCell;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::OnceLock;

use scc::HashMap as SccHashMap;

use crate::router_state::StateEntry;

pub(crate) type Erased = Arc<dyn Any + Send + Sync>;

type StateSlot = Arc<OnceLock<Erased>>;

static GLOBAL_STATE: LazyLock<SccHashMap<TypeId, StateSlot>> = LazyLock::new(SccHashMap::new);

thread_local! {
  static INITIALIZING: RefCell<Vec<TypeId>> = const { RefCell::new(Vec::new()) };
  /// This thread's handles to the global values it read; a set slot never changes.
  static SEEN: RefCell<Vec<(TypeId, Erased)>> = const { RefCell::new(Vec::new()) };
}

/// A stored `T` behind a count of the thread that looked it up, so cloning and dropping it on a
/// worker touch no count the other workers share, as the stored `Arc<T>` would.
#[allow(
  clippy::redundant_allocation,
  reason = "the outer count is the looking-up thread's own, the inner one every thread's"
)]
pub struct StateRef<T>(Arc<Arc<T>>);

impl<T> StateRef<T> {
  pub(crate) fn new(value: Arc<T>) -> Self {
    Self(Arc::new(value))
  }

  /// The stored `Arc<T>` itself; its count is the one every thread shares.
  #[must_use]
  pub fn to_arc(this: &Self) -> Arc<T> {
    Arc::clone(&this.0)
  }
}

impl<T: Send + Sync + 'static> StateRef<T> {
  pub(crate) fn erase(value: Arc<T>) -> Erased {
    Arc::new(value)
  }

  pub(crate) fn unerase(value: Erased) -> Option<Self> {
    value.downcast::<Arc<T>>().ok().map(Self)
  }
}

impl<T> Clone for StateRef<T> {
  fn clone(&self) -> Self {
    Self(Arc::clone(&self.0))
  }
}

impl<T> Deref for StateRef<T> {
  type Target = T;

  fn deref(&self) -> &T {
    &self.0
  }
}

impl<T> AsRef<T> for StateRef<T> {
  fn as_ref(&self) -> &T {
    &self.0
  }
}

impl<T: std::fmt::Debug> std::fmt::Debug for StateRef<T> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    (**self).fmt(f)
  }
}

impl<T: std::fmt::Display> std::fmt::Display for StateRef<T> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    (**self).fmt(f)
  }
}

impl<T: PartialEq> PartialEq for StateRef<T> {
  fn eq(&self, other: &Self) -> bool {
    **self == **other
  }
}

/// The `T` a request reads: its router's, else the process-global one, each counted per thread.
pub fn lookup<T: Send + Sync + 'static>(extensions: &http::Extensions) -> Option<StateRef<T>> {
  extensions
    .get::<StateEntry>()
    .and_then(|entry| entry.0.as_ref()?.get_ref::<T>())
    .or_else(get_state_ref::<T>)
}

fn get_state_ref<T: Send + Sync + 'static>() -> Option<StateRef<T>> {
  let id = TypeId::of::<T>();
  let seen = SEEN.try_with(|seen| {
    let seen = seen.borrow();
    seen
      .iter()
      .find(|(seen, _)| *seen == id)
      .map(|(_, value)| value.clone())
  });
  let value = match seen {
    Ok(Some(value)) => value,
    Ok(None) => {
      let value = StateRef::erase(get_state::<T>()?);
      let _ = SEEN.try_with(|seen| seen.borrow_mut().push((id, value.clone())));
      value
    }
    Err(_) => return get_state::<T>().map(StateRef::new),
  };
  StateRef::unerase(value)
}

struct InitializationGuard;

impl InitializationGuard {
  fn enter<T: 'static>() -> Self {
    let recursive = INITIALIZING.with(|initializing| {
      let mut types = initializing.borrow_mut();
      if types.contains(&TypeId::of::<T>()) {
        return true;
      }
      types.push(TypeId::of::<T>());
      false
    });
    assert!(
      !recursive,
      "recursive state initialization for {}",
      std::any::type_name::<T>()
    );
    Self
  }
}

impl Drop for InitializationGuard {
  fn drop(&mut self) {
    INITIALIZING.with(|initializing| {
      initializing.borrow_mut().pop();
    });
  }
}

/// Returns the process-global value stored for `T`, if any.
///
/// # Examples
///
/// ```rust
/// use tako::state::{get_or_init_state, get_state};
/// use std::sync::Arc;
///
/// // Store and retrieve a string
/// get_or_init_state(|| "Hello, World!".to_string());
/// let message: Option<Arc<String>> = get_state::<String>();
/// assert_eq!(message.as_ref().map(|s| s.as_str()), Some("Hello, World!"));
///
/// // Attempt to retrieve with wrong type returns None
/// let wrong_type: Option<Arc<u32>> = get_state::<u32>();
/// assert!(wrong_type.is_none());
///
/// // Non-existent type returns None
/// let missing: Option<Arc<Vec<u8>>> = get_state::<Vec<u8>>();
/// assert!(missing.is_none());
/// ```
pub fn get_state<T: Send + Sync + 'static>() -> Option<Arc<T>> {
  GLOBAL_STATE
    .read_sync(&TypeId::of::<T>(), |_, slot| slot.get().cloned())
    .flatten()
    .and_then(|v| v.downcast::<T>().ok())
}

/// Returns the global `T`, first storing `init()` if the slot is empty.
///
/// `init` runs at most once, even under concurrent callers, which all get the same `Arc`.
/// A panicking initializer leaves the slot empty for a later attempt. Initializers may
/// initialize other types, but must not form dependency cycles across threads.
/// Recursive initialization of the same type on one thread panics.
pub fn get_or_init_state<T, F>(init: F) -> Arc<T>
where
  T: Send + Sync + 'static,
  F: FnOnce() -> T,
{
  let slot = GLOBAL_STATE
    .entry_sync(TypeId::of::<T>())
    .or_insert_with(|| Arc::new(OnceLock::new()))
    .clone();
  let _guard = InitializationGuard::enter::<T>();
  slot
    .get_or_init(|| Arc::new(init()))
    .clone()
    .downcast::<T>()
    .expect("get_or_init_state type mismatch — global slot already held a different type")
}
