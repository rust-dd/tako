use std::sync::Arc;

use http::HeaderValue;
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::store::SessionRecord;
use super::store::Values;

/// A session handle injected into request extensions. Changes are stored after the handler
/// returned; `409 Conflict` replaces its response when another request got in the way.
#[derive(Clone)]
pub struct Session {
  state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
  values: Values,
  /// Something other than a relaxed key changed.
  changed: bool,
  relaxed: Vec<String>,
  rotated: bool,
  destroyed: bool,
  /// Each cookie repeats the value of a key.
  cookies: Vec<(String, HeaderValue)>,
}

impl Session {
  pub(crate) fn new(values: Values) -> Self {
    Self {
      state: Arc::new(Mutex::new(State {
        values,
        ..State::default()
      })),
    }
  }

  /// `None` when the key is missing or does not deserialize as `T`.
  pub fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
    self
      .state
      .lock()
      .values
      .get(key)
      .and_then(|v| serde_json::from_value(v.clone()).ok())
  }

  /// A value that fails to serialize is dropped.
  pub fn set<T: Serialize>(&self, key: &str, value: T) {
    let mut state = self.state.lock();
    if state.put(key, value) {
      state.changed = true;
      state.relaxed.retain(|relaxed| relaxed != key);
    }
  }

  /// As [`Self::set`], for a value that may be lost, such as a last-seen time: when another
  /// request changed the key meanwhile, its value stays and nothing is refused.
  pub fn set_relaxed<T: Serialize>(&self, key: &str, value: T) {
    let mut state = self.state.lock();
    if state.put(key, value) && !state.relaxed.iter().any(|relaxed| relaxed == key) {
      state.relaxed.push(key.to_string());
    }
  }

  pub fn remove(&self, key: &str) {
    let mut state = self.state.lock();
    state.changed |= state.values.remove(key).is_some();
  }

  /// Empties the data but keeps the id and cookie; log out with [`Self::destroy`].
  pub fn clear(&self) {
    let mut state = self.state.lock();
    state.changed |= !state.values.is_empty();
    state.values.clear();
  }

  /// Removes the stored session and expires the cookie on this response.
  pub fn destroy(&self) {
    let mut state = self.state.lock();
    state.values.clear();
    state.cookies.clear();
    state.destroyed = true;
  }

  pub(crate) fn is_destroyed(&self) -> bool {
    self.state.lock().destroyed
  }

  /// Issues a new id on this response, keeping the data; call it after login or a role change
  /// to prevent session fixation.
  pub fn rotate(&self) {
    self.state.lock().rotated = true;
  }

  /// Lets paired middleware such as CSRF mint fresh tokens alongside the rotated id.
  pub fn rotation_requested(&self) -> bool {
    self.state.lock().rotated
  }

  pub(crate) fn is_changed(&self) -> bool {
    let state = self.state.lock();
    state.changed || !state.relaxed.is_empty()
  }

  /// Whether dropping this request's changes would lose data the application relies on.
  pub(crate) fn must_be_stored(&self) -> bool {
    self.state.lock().changed
  }

  pub(crate) fn to_record(&self, created_at: u64) -> serde_json::Result<Vec<u8>> {
    let data = &self.state.lock().values;
    serde_json::to_vec(&SessionRecord { data, created_at })
  }

  /// Repeats this request's changes to `base` on `current`, which another request stored;
  /// false when both changed one key, even to the same value: two increments of one count.
  pub(crate) fn rebase(&self, base: &Values, mut current: Values) -> bool {
    let mut state = self.state.lock();
    let added = (state.values.keys()).filter(|key| !base.contains_key(*key));
    for key in base.keys().chain(added) {
      let mine = state.values.get(key);
      let theirs = current.get(key);
      if mine == base.get(key) {
        continue;
      }
      if theirs != base.get(key) {
        if !state.relaxed.contains(key) {
          return false;
        }
        // A rotated session must not keep a token issued under the old id.
        if !state.rotated {
          continue;
        }
      }
      match mine.cloned() {
        Some(value) => current.insert(key.clone(), value),
        None => current.remove(key),
      };
    }
    let State {
      values, cookies, ..
    } = &mut *state;
    cookies.retain(|(key, _)| current.get(key) == values.get(key));
    *values = current;
    true
  }

  /// A cookie that repeats the value of `key`, sent only once that value is stored.
  pub(crate) fn defer_cookie(&self, key: &str, cookie: HeaderValue) {
    self.state.lock().cookies.push((key.to_string(), cookie));
  }

  pub(crate) fn take_cookies(&self) -> impl Iterator<Item = HeaderValue> + use<> {
    let cookies = std::mem::take(&mut self.state.lock().cookies);
    cookies.into_iter().map(|(_, cookie)| cookie)
  }
}

impl State {
  /// Whether this changed the value.
  fn put<T: Serialize>(&mut self, key: &str, value: T) -> bool {
    let Ok(value) = serde_json::to_value(value) else {
      return false;
    };
    if self.values.get(key) == Some(&value) {
      return false;
    }
    self.values.insert(key.to_string(), value);
    true
  }
}
