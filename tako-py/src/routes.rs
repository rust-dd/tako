//! Finds conflicting and malformed routes when they are registered, before a server starts.

use std::collections::HashMap;

use http::Method;
use matchit::InsertError;
use parking_lot::Mutex;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use tako_rs_core::router::canonical_path;

/// The paths of each method, matched as tako's router matches them.
#[pyclass(frozen, module = "tako._native")]
#[derive(Default)]
pub struct RouteTable(Mutex<HashMap<String, matchit::Router<()>>>);

#[pymethods]
impl RouteTable {
  #[new]
  fn new() -> Self {
    Self::default()
  }

  /// Raises `ValueError` if tako's router would not take the route.
  fn add(&self, method: &str, path: &str) -> PyResult<()> {
    if Method::from_bytes(method.as_bytes()).is_err() {
      return refuse(format!("{method:?} is not an HTTP method"));
    }
    if !path.starts_with('/') {
      return refuse(format!("the path {path:?} does not start with a slash"));
    }
    if let Some(found) = unencoded(path) {
      return refuse(format!(
        "the path {path:?} has {found:?}, which requests only have percent-encoded"
      ));
    }
    let path = &*canonical_path(path);
    let mut methods = self.0.lock();
    let table = methods.entry(method.to_owned()).or_default();
    match table.insert(path, ()) {
      Ok(()) => Ok(()),
      Err(InsertError::Conflict { with }) if with == path => {
        refuse(format!("{method} {path} is registered twice"))
      }
      Err(InsertError::Conflict { with }) => refuse(format!(
        "{method} {path} matches the same requests as {with}"
      )),
      Err(error) => refuse(format!("{method} {path}: {error}")),
    }
  }
}

/// A character outside of the parameters that would keep the route from ever matching.
fn unencoded(path: &str) -> Option<char> {
  let mut in_parameter = false;
  path.chars().find(|&char| {
    match char {
      '{' => in_parameter = true,
      '}' => in_parameter = false,
      _ => {}
    }
    !in_parameter && (!char.is_ascii_graphic() || matches!(char, '?' | '#'))
  })
}

fn refuse(message: String) -> PyResult<()> {
  Err(PyValueError::new_err(message))
}
