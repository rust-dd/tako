//! Starts plain routes' handlers without the full pipeline; entries on a recycled extension
//! map are rewritten in place, so no request sees those of the request before it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use http::Extensions;
use http::Method;

use super::Mode;
use super::Router;
use crate::conn_info::ConnInfo;
use crate::extractors::Entries;
use crate::extractors::body::BodyLimit;
use crate::extractors::params::PathParams;
use crate::handler::HandlerFuture;
use crate::recycle;
use crate::route::Route;
use crate::router_state::MatchedPath;
use crate::router_state::RouterState;
use crate::types::Request;

/// How [`Router::begin`] handled a request.
// Matched at once on the stack; boxing would allocate on every full-pipeline request.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Dispatch<M: Mode = super::Shared> {
  /// The matched route's handler is running; the future yields its response.
  Handler(HandlerFuture<M::Kind>),
  /// The request needs middleware, a timeout, a response hook, or a fallback;
  /// finish it with [`Router::dispatch_full`].
  Full(Request),
}

impl<M: Mode> Router<M> {
  /// Starts the handler at once when no middleware, timeout, guard, signal or error hook
  /// applies; with `peer` set, a plain route gets only the entries its extractors list.
  pub(crate) fn begin(&self, req: Request, peer: Option<SocketAddr>) -> Dispatch<M> {
    let info = peer.map(ConnInfo::tcp);
    self.begin_with_info(req, info.as_ref())
  }

  /// Attaches transport metadata only when the handler or full pipeline can read it.
  pub(crate) fn begin_with_info(&self, req: Request, info: Option<&ConnInfo>) -> Dispatch<M> {
    if req.method() == Method::HEAD || !self.serves_plain_routes() {
      return Dispatch::Full(with_info(req, info));
    }
    let (mut parts, body) = req.into_parts();
    let Some(matched) = self
      .inner
      .get(&parts.method)
      .and_then(|routes| routes.at(parts.uri.path()).ok())
    else {
      return Dispatch::Full(with_info(Request::from_parts(parts, body), info));
    };
    let route: &Route<M> = matched.value;
    if !self.is_plain(route) {
      return Dispatch::Full(with_info(Request::from_parts(parts, body), info));
    }
    let needs = route.handler.entries();
    if needs == Entries::ALL {
      if let Some(info) = info {
        attach_info(&mut parts.extensions, info);
      }
      set_params(&mut parts.extensions, route, &matched.params);
      set_matched_path(&mut parts.extensions, route);
      self.set_route_entries(&mut parts.extensions, Some(route));
      parts
        .extensions
        .get_or_insert_with(|| crate::router_state::OriginalUriMarker(parts.uri.clone()));
    } else if needs != Entries::NONE {
      self.attach_listed(&mut parts.extensions, route, &matched.params, info, needs);
    }
    Dispatch::Handler(route.handler.call(Request::from_parts(parts, body)))
  }

  /// Attaches the listed entries; on a recycled map it also drops the
  /// framework entries of an earlier request that `needs` leaves out.
  fn attach_listed(
    &self,
    extensions: &mut Extensions,
    route: &Route<M>,
    params: &matchit::Params<'_, '_>,
    info: Option<&ConnInfo>,
    needs: Entries,
  ) {
    let recycled = info.is_some() && extensions.is_empty();
    if recycled {
      *extensions = recycle::take_extensions();
    }
    let mut set = Entries::NONE;
    let mut count = 0;
    if let Some(info) = info.filter(|_| needs.contains(Entries::CONN)) {
      set_info(extensions, info);
      set = set.union(Entries::CONN);
      count += 1 + usize::from(info.peer.as_socket().is_some());
    }
    if needs.contains(Entries::PARAMS) && !params.is_empty() {
      set_params(extensions, route, params);
      set = set.union(Entries::PARAMS);
      count += 1;
    }
    if needs.contains(Entries::MATCHED_PATH) {
      set_matched_path(extensions, route);
      set = set.union(Entries::MATCHED_PATH);
      count += 1;
    }
    if needs.contains(Entries::STATE)
      && let Some(state) = self.state_for(Some(route))
    {
      set_state(extensions, state);
      count += 1;
    }
    if needs.contains(Entries::BODY_LIMIT)
      && let Some(limit) = route.body_limit.or(self.body_limit)
    {
      *extensions.get_or_insert(limit) = limit;
      set = set.union(Entries::BODY_LIMIT);
      count += 1;
    }
    if needs.contains(Entries::SIMD_JSON)
      && let Some(mode) = route.get_simd_json_mode()
    {
      extensions.insert(mode);
      count += 1;
    }
    if recycled && extensions.len() > count {
      drop_unset(extensions, set);
    }
  }

  fn serves_plain_routes(&self) -> bool {
    #[cfg(feature = "plugins")]
    if self.setup_plugins_once().is_err() {
      return false;
    }
    !self.has_global_middleware.load(Ordering::Acquire)
      && self.error_handler.is_none()
      && self.client_error_handler.is_none()
      && self.error_handler_with_parts.is_none()
  }

  fn is_plain(&self, route: &Route<M>) -> bool {
    #[cfg(feature = "plugins")]
    if route.setup_plugins_once().is_err() {
      return false;
    }
    #[cfg(feature = "signals")]
    if super::request_signals::listening(&self.signals, Some(route)) {
      return false;
    }
    let timeout_router = route.scoped_timeout.as_deref().unwrap_or(self);
    !route.has_middleware.load(Ordering::Acquire)
      && route.protocol_guard().is_none()
      && route
        .get_timeout()
        .or(timeout_router.timeout)
        .or(self.timeout)
        .is_none()
  }

  /// Sets the state and body-limit entries for `route`, or for an unmatched request;
  /// a recycled map never carries router state, since recycling drops it.
  pub(super) fn set_route_entries(&self, extensions: &mut Extensions, route: Option<&Route<M>>) {
    if let Some(state) = self.state_for(route) {
      set_state(extensions, state);
    }
    match route.and_then(|route| route.body_limit).or(self.body_limit) {
      Some(limit) => *extensions.get_or_insert(limit) = limit,
      None if crate::recycle::router_entries_pooled() => {
        extensions.remove::<BodyLimit>();
      }
      None => {}
    }
    if let Some(mode) = route.and_then(Route::get_simd_json_mode) {
      extensions.insert(mode);
    }
  }
}

impl<M: Mode> Router<M> {
  /// This thread's handle to the state `route` reads, so requests clone no shared count.
  fn state_for<'r>(&'r self, route: Option<&'r Route<M>>) -> Option<&'r Arc<RouterState>> {
    if let Some(route) = route
      && let Some(state) = &route.scoped_state
    {
      return Some(route.per_thread.state(state));
    }
    self
      .has_router_state
      .load(Ordering::Acquire)
      .then(|| self.per_thread.state(&self.router_state))
  }
}

/// Adds the connection entries for a full-pipeline request.
fn with_info(mut req: Request, info: Option<&ConnInfo>) -> Request {
  if let Some(info) = info {
    let extensions = req.extensions_mut();
    let recycled = extensions.is_empty();
    attach_info(extensions, info);
    if recycled {
      // The full pipeline may start on a worker that has never pooled a body limit.
      extensions.remove::<BodyLimit>();
    }
  }
  req
}

/// Adds `ConnInfo` and the peer address, building on a recycled map unless the
/// transport already attached entries, such as the upgrade handle.
pub(super) fn attach_info(extensions: &mut Extensions, info: &ConnInfo) {
  if extensions.is_empty() {
    *extensions = recycle::take_extensions();
  }
  set_info(extensions, info);
}

fn set_info(extensions: &mut Extensions, info: &ConnInfo) {
  match extensions.get_mut::<ConnInfo>() {
    Some(current) => *current = info.clone(),
    None => {
      extensions.insert(info.clone());
    }
  }
  if let Some(peer) = info.peer.as_socket() {
    *extensions.get_or_insert(*peer) = *peer;
  } else {
    extensions.remove::<SocketAddr>();
  }
}

fn set_state(extensions: &mut Extensions, state: &Arc<RouterState>) {
  match extensions.get_mut::<Arc<RouterState>>() {
    Some(current) if Arc::ptr_eq(current, state) => {}
    Some(current) => *current = Arc::clone(state),
    None => {
      extensions.insert(Arc::clone(state));
    }
  }
}

/// Removes the recyclable entries that `set` does not include.
fn drop_unset(extensions: &mut Extensions, set: Entries) {
  if !set.contains(Entries::CONN) {
    extensions.remove::<ConnInfo>();
    extensions.remove::<SocketAddr>();
  }
  if !set.contains(Entries::PARAMS) {
    extensions.remove::<PathParams>();
  }
  if !set.contains(Entries::MATCHED_PATH) {
    extensions.remove::<MatchedPath>();
  }
  if !set.contains(Entries::BODY_LIMIT) {
    extensions.remove::<BodyLimit>();
  }
}

/// Stores the matched parameters, reusing a recycled entry and its strings.
pub(super) fn set_params<M: Mode>(
  extensions: &mut Extensions,
  route: &Route<M>,
  params: &matchit::Params<'_, '_>,
) {
  if params.is_empty() {
    extensions.remove::<PathParams>();
    return;
  }
  let stored = &mut extensions.get_or_insert_with(PathParams::default).0;
  stored.truncate(params.len());
  for (index, (key, value)) in params.iter().enumerate() {
    if let Some((stored_key, stored_value)) = stored.get_mut(index) {
      if **stored_key != *key {
        *stored_key = route_key(route, key);
      }
      stored_value.clear();
      stored_value.push_str(value);
    } else {
      stored.push((route_key(route, key), value.to_owned()));
    }
  }
}

/// Points the request's `MatchedPath` at `route`, reusing a recycled entry.
pub(super) fn set_matched_path<M: Mode>(extensions: &mut Extensions, route: &Route<M>) {
  match extensions.get_mut::<MatchedPath>() {
    Some(current) if *current.0 == *route.path => {}
    Some(current) => current.0 = route.matched_path(),
    None => {
      extensions.insert(MatchedPath(route.matched_path()));
    }
  }
}

/// Drops route entries a recycled map may carry into an unmatched request.
pub(super) fn clear_route_entries(extensions: &mut Extensions) {
  extensions.remove::<MatchedPath>();
  extensions.remove::<PathParams>();
}

fn route_key<M: Mode>(route: &Route<M>, key: &str) -> Arc<str> {
  route
    .parameter_keys
    .iter()
    .find(|candidate| candidate.as_ref() == key)
    .cloned()
    .unwrap_or_else(|| Arc::from(key))
}

#[cfg(test)]
mod tests;
