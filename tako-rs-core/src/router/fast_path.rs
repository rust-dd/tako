//! Starts plain routes' handlers without the full pipeline; entries on a recycled extension
//! map are rewritten in place, so no request sees those of the request before it.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use http::Extensions;
use http::Method;

use super::Chain;
use super::Guard;
use super::Mode;
use super::Router;
use super::escapes::has_lower_escape;
use super::observe::Observed;
use crate::conn_info::ConnInfo;
use crate::extractors::Entries;
use crate::extractors::body::BodyLimit;
use crate::extractors::params::InvalidPathParam;
use crate::extractors::params::PathParams;
use crate::handler::HandlerFuture;
use crate::middleware::Next;
use crate::middleware::Started;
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
  /// The matched route's middleware is running, ahead of its handler, or the router answered a
  /// request without a route itself.
  Chain(Started<M>),
  /// The matched route is running, and its response goes through a [`Guarded`](super::Guarded).
  Guarded(Started<M>, Guard<M>),
  /// The request needs a signal, a protocol guard, a respelled path or the like; finish it with
  /// [`Router::dispatch_full`].
  Full(Request),
}

/// What a matched route needs beyond its handler.
enum Lane {
  Plain,
  Chain,
  Guarded,
  Full,
}

impl<M: Mode> Router<M> {
  /// Starts the handler, or the middleware ahead of it, at once when nothing needs the full
  /// pipeline; with `peer` set, a route gets only the entries its handler and middleware list.
  pub(crate) fn begin(&self, req: Request, peer: Option<SocketAddr>) -> Dispatch<M> {
    let info = peer.map(ConnInfo::tcp);
    self.begin_with_info(req, info.as_ref())
  }

  /// Attaches transport metadata only when the handler or full pipeline can read it.
  pub(crate) fn begin_with_info(&self, req: Request, info: Option<&ConnInfo>) -> Dispatch<M> {
    if !self.starts_routes() || (self.has_escapes && has_lower_escape(req.uri().path())) {
      return Dispatch::Full(with_info(req, info));
    }
    let (mut parts, body) = req.into_parts();
    let Some(matched) = self.route_at(&parts.method, parts.uri.path()) else {
      let req = Request::from_parts(parts, body);
      return (self.begin_unmatched(&req)).unwrap_or_else(|| Dispatch::Full(with_info(req, info)));
    };
    let route: &Route<M> = matched.value;
    match self.lane(route) {
      Lane::Plain => {}
      Lane::Chain => {
        let chain = self.chain_lane(
          route,
          &mut parts.extensions,
          &parts.uri,
          &matched.params,
          info,
        );
        return Dispatch::Chain(Self::start_chain(chain, Request::from_parts(parts, body)));
      }
      Lane::Guarded => {
        let chain = self.guarded_lane(
          route,
          &mut parts.extensions,
          &parts.uri,
          &matched.params,
          info,
        );
        return self.start_guarded(route, chain, Request::from_parts(parts, body));
      }
      Lane::Full => return Dispatch::Full(with_info(Request::from_parts(parts, body), info)),
    }
    let needs = route.handler.entries();
    self.attach(
      &mut parts.extensions,
      &parts.uri,
      route,
      &matched.params,
      info,
      needs,
    );
    Dispatch::Handler(route.handler.call(Request::from_parts(parts, body)))
  }

  /// The entries in `needs`; every entry the full pipeline sets when it lists all of them.
  #[inline]
  fn attach(
    &self,
    extensions: &mut Extensions,
    uri: &http::Uri,
    route: &Route<M>,
    params: &matchit::Params<'_, '_>,
    info: Option<&ConnInfo>,
    needs: Entries,
  ) {
    if needs == Entries::ALL {
      self.attach_all(extensions, uri, route, params, info);
    } else if needs != Entries::NONE {
      self.attach_listed(extensions, route, params, info, needs);
    }
  }

  /// Every entry the full pipeline sets.
  fn attach_all(
    &self,
    extensions: &mut Extensions,
    uri: &http::Uri,
    route: &Route<M>,
    params: &matchit::Params<'_, '_>,
    info: Option<&ConnInfo>,
  ) {
    if let Some(info) = info {
      attach_info(extensions, info);
    }
    set_params(extensions, route, params);
    set_matched_path(extensions, route);
    self.set_route_entries(extensions, Some(route));
    extensions.get_or_insert_with(|| crate::router_state::OriginalUriMarker(uri.clone()));
  }

  /// The route's chain, after attaching the entries its steps and its handler read; out of
  /// line, as is [`Self::start_chain`], so the plain lane's code stays as small as before.
  #[inline(never)]
  fn chain_lane(
    &self,
    route: &Route<M>,
    extensions: &mut Extensions,
    uri: &http::Uri,
    params: &matchit::Params<'_, '_>,
    info: Option<&ConnInfo>,
  ) -> Arc<Chain<M>> {
    let chain = self.route_chain(route);
    let needs = chain.entries.union(route.handler.entries());
    self.attach(extensions, uri, route, params, info, needs);
    chain
  }

  /// Attaches what the route reads, with its chain if it has middleware.
  #[inline(never)]
  fn guarded_lane(
    &self,
    route: &Route<M>,
    extensions: &mut Extensions,
    uri: &http::Uri,
    params: &matchit::Params<'_, '_>,
    info: Option<&ConnInfo>,
  ) -> Option<Arc<Chain<M>>> {
    if self.runs_middleware(route) {
      return Some(self.chain_lane(route, extensions, uri, params, info));
    }
    let needs = route.handler.entries();
    self.attach(extensions, uri, route, params, info, needs);
    None
  }

  #[inline(never)]
  fn start_guarded(
    &self,
    route: &Route<M>,
    chain: Option<Arc<Chain<M>>>,
    req: Request,
  ) -> Dispatch<M> {
    let head = *req.method() == Method::HEAD;
    let method = if head { &Method::HEAD } else { &route.method };
    let observed = (self.observers.any()).then(|| self.start_observed(method, Some(&route.path)));
    let started = match chain {
      Some(chain) => Self::start_chain(chain, req),
      None => Started::Handler {
        future: route.handler.call(req),
      },
    };
    Dispatch::Guarded(
      started,
      Guard::new(route, head, observed.map(Observed::pause)),
    )
  }

  #[inline(never)]
  pub(super) fn start_chain(chain: Arc<Chain<M>>, req: Request) -> Started<M> {
    let next = Next {
      chain,
      index: 0,
      endpoint: None,
    };
    next.start(req)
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
      set = set.union(Entries::STATE);
      count += 1;
    }
    if needs.contains(Entries::BODY_LIMIT) {
      if let Some(limit) = route.buffering.limit.or(self.buffering.limit) {
        *extensions.get_or_insert(limit) = limit;
        set = set.union(Entries::BODY_LIMIT);
        count += 1;
      }
      count += (self.buffering).attach(Some(&route.buffering), extensions);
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

  /// Whether any request may skip the full pipeline.
  fn starts_routes(&self) -> bool {
    #[cfg(feature = "plugins")]
    if self.setup_plugins_once().is_err() {
      return false;
    }
    self.error_handler_with_parts.is_none()
  }

  pub(super) fn runs_middleware(&self, route: &Route<M>) -> bool {
    self.has_global_middleware.load(Ordering::Acquire)
      || route.has_middleware.load(Ordering::Acquire)
  }

  fn lane(&self, route: &Route<M>) -> Lane {
    #[cfg(feature = "plugins")]
    if route.setup_plugins_once().is_err() {
      return Lane::Full;
    }
    #[cfg(feature = "signals")]
    if super::request_signals::listening(&self.signals, Some(route)) {
      return Lane::Full;
    }
    let (scope, timeout) = self.timeout_of(Some(route));
    if route.protocol_guard().is_some() || (timeout.is_some() && scope.timeout_fallback.is_some()) {
      Lane::Full
    } else if timeout.is_some()
      || self.error_handler.is_some()
      || self.client_error_handler.is_some()
      || self.observers.any()
    {
      Lane::Guarded
    } else if self.runs_middleware(route) {
      Lane::Chain
    } else {
      Lane::Plain
    }
  }

  /// Sets the state and body entries for `route`, or for an unmatched request.
  pub(super) fn set_route_entries(&self, extensions: &mut Extensions, route: Option<&Route<M>>) {
    if let Some(state) = self.state_for(route) {
      set_state(extensions, state);
    } else if (extensions.get::<Arc<RouterState>>()).is_some_and(|state| state.is_placeholder()) {
      extensions.remove::<Arc<RouterState>>();
    }
    let scoped = route.map(|route| &route.buffering);
    self.buffering.attach(scoped, extensions);
    match (scoped.and_then(|scoped| scoped.limit)).or(self.buffering.limit) {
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
    (self.router_state.used()).then(|| self.per_thread.state(&self.router_state))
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
  let state = Arc::clone(state);
  match extensions.get_mut::<Arc<RouterState>>() {
    Some(current) => *current = state,
    None => {
      extensions.insert(state);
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
  if !set.contains(Entries::STATE) {
    extensions.remove::<Arc<RouterState>>();
  }
  if !set.contains(Entries::BODY_LIMIT) {
    extensions.remove::<BodyLimit>();
  }
}

/// Stores the matched parameters decoded, reusing a recycled entry and its strings.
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
    let Some(value) = decoded(value) else {
      extensions.remove::<PathParams>();
      extensions.insert(InvalidPathParam(route.parameter_key(key)));
      return;
    };
    if let Some((stored_key, stored_value)) = stored.get_mut(index) {
      if **stored_key != *key {
        *stored_key = route.parameter_key(key);
      }
      stored_value.clear();
      stored_value.push_str(&value);
    } else {
      stored.push((route.parameter_key(key), value.into_owned()));
    }
  }
}

/// `value` with its percent escapes resolved, `None` if that is not UTF-8.
#[inline]
fn decoded(value: &str) -> Option<Cow<'_, str>> {
  if !value.as_bytes().contains(&b'%') {
    return Some(Cow::Borrowed(value));
  }
  percent_encoding::percent_decode_str(value)
    .decode_utf8()
    .ok()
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

#[cfg(test)]
mod tests;
