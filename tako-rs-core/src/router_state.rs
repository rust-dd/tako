//! Per-router typed state, which `State<T>` reads.

use std::any::TypeId;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use scc::HashMap as SccHashMap;
use thread_local::ThreadLocal;

use crate::extractors::Entries;
use crate::extractors::Ready;
use crate::state::Erased;
use crate::state::StateRef;

/// Counts inserts into every state, so values a thread already read know when to be read again.
static VERSION: AtomicU64 = AtomicU64::new(0);

thread_local! {
  static PLACEHOLDER: Arc<RouterState> = Arc::new(RouterState {
    placeholder: true,
    ..RouterState::new()
  });
}

/// What a recycled extension map holds instead of a router's state, so that attaching the next one
/// allocates nothing. Every request on the thread shares it, so no handler may see it.
pub(crate) fn placeholder() -> Arc<RouterState> {
  PLACEHOLDER.with(Arc::clone)
}

/// The URI at the first router entry, preserved when middleware or a nested dispatch rewrites it.
#[derive(Debug, Clone)]
pub struct OriginalUriMarker(pub http::Uri);

/// Values keyed by type; a nested route's state also searches the states it was layered on.
#[derive(Default)]
pub struct RouterState {
  inner: SccHashMap<TypeId, Erased>,
  parents: Vec<Arc<RouterState>>,
  /// A per-thread handle's target, which every call reaches instead.
  forward: Option<Forward>,
  /// Set by the first insert, so that requests skip a state that has never held a value.
  used: AtomicBool,
  placeholder: bool,
}

struct Forward {
  target: Arc<RouterState>,
  /// What each thread read through the handle, so its requests take no lock other threads take.
  seen: ThreadLocal<RefCell<Seen>>,
}

#[derive(Default)]
struct Seen {
  version: u64,
  /// The thread's own handles to the target's values; `None` where the target has none.
  values: Vec<(TypeId, Option<Erased>)>,
}

/// A type an extractor reads from the router's state, for its `STATE` list.
#[derive(Clone, Copy)]
pub struct StateType {
  id: TypeId,
  name: fn() -> &'static str,
}

impl StateType {
  #[must_use]
  pub const fn of<T: Send + Sync + 'static>() -> Self {
    Self {
      id: TypeId::of::<T>(),
      name: std::any::type_name::<T>,
    }
  }

  /// The type's name, for messages.
  #[must_use]
  pub fn name(&self) -> &'static str {
    (self.name)()
  }
}

impl std::fmt::Debug for StateType {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_tuple("StateType").field(&self.name()).finish()
  }
}

impl PartialEq for StateType {
  fn eq(&self, other: &Self) -> bool {
    self.id == other.id
  }
}

impl Eq for StateType {}

/// Routes that need state which neither their router nor one it is nested in holds. A server
/// with such a route does not start.
#[derive(Debug, Clone)]
pub struct MissingRouteState {
  pub(crate) missing: Vec<(StateType, Vec<String>)>,
}

impl MissingRouteState {
  /// Each missing type's name, and the routes that need it, such as `GET /users`.
  pub fn iter(&self) -> impl Iterator<Item = (&'static str, &[String])> {
    (self.missing.iter()).map(|(missing, routes)| (missing.name(), routes.as_slice()))
  }
}

impl std::fmt::Display for MissingRouteState {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    const NAMED: usize = 3;
    f.write_str("the router has no state of type ")?;
    for (index, (name, routes)) in self.iter().enumerate() {
      let separator = if index > 0 { "; " } else { "" };
      let named = routes[..routes.len().min(NAMED)].join(", ");
      write!(f, "{separator}{name} for {named}")?;
      if routes.len() > NAMED {
        write!(f, " and {} more", routes.len() - NAMED)?;
      }
    }
    f.write_str("; add it with `Router::with_state`")
  }
}

impl std::error::Error for MissingRouteState {}

impl std::fmt::Debug for RouterState {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("RouterState").finish_non_exhaustive()
  }
}

impl RouterState {
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  pub(crate) fn is_placeholder(&self) -> bool {
    self.placeholder
  }

  /// Whether a value was ever inserted; not for a handle or a layered state.
  pub(crate) fn used(&self) -> bool {
    self.used.load(Ordering::Acquire)
  }

  pub(crate) fn layered(child: Arc<Self>, parent: Arc<Self>) -> Self {
    Self {
      parents: vec![child, parent],
      ..Self::default()
    }
  }

  /// A handle that reads and writes `target`; one per thread keeps requests from all
  /// counting references to `target` itself.
  pub(crate) fn forwarding(target: Arc<Self>) -> Self {
    Self {
      forward: Some(Forward {
        target,
        seen: ThreadLocal::new(),
      }),
      ..Self::default()
    }
  }

  /// Insert (or replace) the value associated with `T`.
  pub fn insert<T: Send + Sync + 'static>(&self, value: T) {
    if let Some(forward) = &self.forward {
      return forward.target.insert(value);
    }
    self.inner.upsert_sync(TypeId::of::<T>(), Arc::new(value));
    self.used.store(true, Ordering::Release);
    VERSION.fetch_add(1, Ordering::Release);
  }

  /// Returns the `T`, looking through the layered states when this one has none.
  pub fn get<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
    if let Some(forward) = &self.forward {
      return forward.target.get::<T>();
    }
    self
      .inner
      .read_sync(&TypeId::of::<T>(), |_, v| Arc::clone(v))
      .and_then(|v| v.downcast::<T>().ok())
      .or_else(|| self.parents.iter().find_map(|parent| parent.get::<T>()))
  }

  /// Whether [`Self::get`] finds a value of this type.
  pub(crate) fn has(&self, wanted: StateType) -> bool {
    if let Some(forward) = &self.forward {
      return forward.target.has(wanted);
    }
    self.inner.contains_sync(&wanted.id) || self.parents.iter().any(|parent| parent.has(wanted))
  }

  /// The `T` of [`Self::get`] behind a count of this thread's; a per-thread handle keeps what
  /// its thread read until the next insert into any state.
  pub(crate) fn get_ref<T: Send + Sync + 'static>(&self) -> Option<StateRef<T>> {
    let Some(forward) = &self.forward else {
      return self.get::<T>().map(StateRef::new);
    };
    let mut seen = forward.seen.get_or_default().borrow_mut();
    let version = VERSION.load(Ordering::Acquire);
    if seen.version != version {
      seen.values.clear();
      seen.version = version;
    }
    let id = TypeId::of::<T>();
    if let Some((_, value)) = seen.values.iter().find(|(seen, _)| *seen == id) {
      return value.clone().and_then(StateRef::unerase);
    }
    let value = forward.target.get::<T>().map(StateRef::erase);
    seen.values.push((id, value.clone()));
    value.and_then(StateRef::unerase)
  }

  pub fn is_empty(&self) -> bool {
    if let Some(forward) = &self.forward {
      return forward.target.is_empty();
    }
    self.inner.is_empty() && self.parents.iter().all(|parent| parent.is_empty())
  }

  /// Number of distinct types currently stored.
  pub fn len(&self) -> usize {
    let mut types = std::collections::HashSet::new();
    self.collect_types(&mut types);
    types.len()
  }
  fn collect_types(&self, types: &mut std::collections::HashSet<TypeId>) {
    if let Some(forward) = &self.forward {
      return forward.target.collect_types(types);
    }
    self.inner.iter_sync(|key, _| {
      types.insert(*key);
      true
    });
    for parent in &self.parents {
      parent.collect_types(types);
    }
  }
}

/// The matched route template, such as `/users/{id}`, as a request extension and extractor.
#[derive(Debug, Clone)]
pub struct MatchedPath(pub Arc<str>);

impl MatchedPath {
  #[inline]
  pub fn as_str(&self) -> &str {
    &self.0
  }
}

impl<'a> crate::extractors::FromRequest<'a> for MatchedPath {
  type Error = MatchedPathMissing;
  const ENTRIES: Entries = Entries::MATCHED_PATH;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut crate::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(
      req
        .extensions()
        .get::<MatchedPath>()
        .cloned()
        .ok_or(MatchedPathMissing),
    )
  }
}

impl<'a> crate::extractors::FromRequestParts<'a> for MatchedPath {
  type Error = MatchedPathMissing;
  const ENTRIES: Entries = Entries::MATCHED_PATH;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut http::request::Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(
      parts
        .extensions
        .get::<MatchedPath>()
        .cloned()
        .ok_or(MatchedPathMissing),
    )
  }
}

/// Rejection when no [`MatchedPath`] extension is on the request.
#[derive(Debug)]
pub struct MatchedPathMissing;

impl MatchedPathMissing {
  const MESSAGE: &'static str = "matched path is unavailable on this request";
}

impl std::fmt::Display for MatchedPathMissing {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(Self::MESSAGE)
  }
}

impl std::error::Error for MatchedPathMissing {}

impl crate::responder::Responder for MatchedPathMissing {
  fn into_response(self) -> crate::types::Response {
    let mut res = crate::types::Response::new(crate::body::TakoBody::from(Self::MESSAGE));
    *res.status_mut() = http::StatusCode::INTERNAL_SERVER_ERROR;
    crate::responder::FrameworkGenerated::mark(res)
  }
}
