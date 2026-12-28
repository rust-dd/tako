use std::collections::HashMap;

use http::StatusCode;
use parking_lot::Mutex;
use tako_rs_core::router::Completed;
use tako_rs_core::router::EndedStream;
use tako_rs_core::types::BuildHasher;
use thread_local::ThreadLocal;

use super::recorder::method_label;

/// What each thread counted of the requests it served, so that cores share nothing until an
/// export goes through the threads.
pub(super) struct Counts<V: Send>(ThreadLocal<Mutex<Thread<V>>>);

pub(super) struct Thread<V> {
  routes: HashMap<Box<str>, Vec<Series<V>>, BuildHasher>,
  unmatched: Vec<Series<V>>,
  /// Starts less ends; a request may end on another thread, so only the sum of all means much.
  active: i64,
  /// Response bodies that are streams, counted like `active`.
  streams: i64,
}

pub(super) struct Series<V> {
  pub(super) method: Box<str>,
  pub(super) status: Option<StatusCode>,
  pub(super) value: V,
}

impl<V: Send> Default for Counts<V> {
  fn default() -> Self {
    Self(ThreadLocal::new())
  }
}

impl<V: Send> Counts<V> {
  pub(super) fn start(&self) {
    self.0.get_or_default().lock().active += 1;
  }

  /// The requests in progress.
  pub(super) fn active(&self) -> i64 {
    self.0.iter().map(|thread| thread.lock().active).sum()
  }

  /// The response streams on their way.
  pub(super) fn streams(&self) -> i64 {
    self.0.iter().map(|thread| thread.lock().streams).sum()
  }

  /// `new` makes the first value of a series.
  pub(super) fn record(
    &self,
    request: &Completed<'_>,
    new: impl FnOnce() -> V,
    update: impl FnOnce(&mut V),
  ) {
    let mut thread = self.0.get_or_default().lock();
    let method = method_label(request.method, request.route);
    thread.active -= 1;
    thread.streams += i64::from(request.body.is_none());
    thread.update(request.route, method, request.outcome.status(), new, update);
  }

  /// Counts the end of a stream; see [`Self::record`].
  pub(super) fn record_stream(
    &self,
    stream: &EndedStream<'_>,
    new: impl FnOnce() -> V,
    update: impl FnOnce(&mut V),
  ) {
    let mut thread = self.0.get_or_default().lock();
    let method = method_label(stream.method, stream.route);
    thread.streams -= 1;
    thread.update(stream.route, method, Some(stream.status), new, update);
  }

  pub(super) fn for_each_thread(&self, mut f: impl FnMut(&mut Thread<V>)) {
    for thread in &self.0 {
      f(&mut thread.lock());
    }
  }
}

impl<V> Default for Thread<V> {
  fn default() -> Self {
    Self {
      routes: HashMap::default(),
      unmatched: Vec::new(),
      active: 0,
      streams: 0,
    }
  }
}

impl<V> Thread<V> {
  pub(super) fn update(
    &mut self,
    route: Option<&str>,
    method: &str,
    status: Option<StatusCode>,
    new: impl FnOnce() -> V,
    update: impl FnOnce(&mut V),
  ) {
    let list = match route {
      None => &mut self.unmatched,
      Some(route) => match self.routes.get_mut(route) {
        Some(list) => list,
        None => self.routes.entry(route.into()).or_default(),
      },
    };
    let known =
      (list.iter()).position(|series| series.status == status && *series.method == *method);
    let at = known.unwrap_or_else(|| {
      list.push(Series {
        method: method.into(),
        status,
        value: new(),
      });
      list.len() - 1
    });
    update(&mut list[at].value);
  }

  /// Every series with its route.
  pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = (Option<&str>, &mut Series<V>)> {
    let routes = (self.routes.iter_mut())
      .flat_map(|(route, list)| list.iter_mut().map(|series| (Some(&**route), series)));
    routes.chain(self.unmatched.iter_mut().map(|series| (None, series)))
  }
}
