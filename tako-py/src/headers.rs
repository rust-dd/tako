//! The headers of a request or a response, by name in any case.

use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use pyo3::exceptions::PyKeyError;
use pyo3::exceptions::PyTypeError;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3::types::PyIterator;
use pyo3::types::PyList;

use crate::request::PyRequest;
use crate::response::PyResponse;

/// A view, so that a write to `response.headers` reaches the response.
#[pyclass(frozen, mapping, module = "tako")]
pub struct Headers(Owner);

enum Owner {
  Request(Py<PyRequest>),
  Response(Py<PyResponse>),
}

impl Headers {
  pub fn of_request(request: Bound<'_, PyRequest>) -> Self {
    Self(Owner::Request(request.unbind()))
  }

  pub fn of_response(response: Bound<'_, PyResponse>) -> Self {
    Self(Owner::Response(response.unbind()))
  }

  fn read<R>(&self, py: Python<'_>, read: impl FnOnce(&HeaderMap) -> R) -> PyResult<R> {
    match &self.0 {
      Owner::Request(request) => Ok(read(request.get().header_map())),
      Owner::Response(response) => Ok(read(&response.try_borrow(py)?.headers)),
    }
  }

  fn write<R>(&self, py: Python<'_>, write: impl FnOnce(&mut HeaderMap) -> R) -> PyResult<R> {
    match &self.0 {
      Owner::Request(_) => Err(PyTypeError::new_err("the headers of a request are fixed")),
      Owner::Response(response) => Ok(write(&mut response.try_borrow_mut(py)?.headers)),
    }
  }
}

#[pymethods]
impl Headers {
  /// The value of `name`; those of a repeated header are joined with a comma.
  fn __getitem__(&self, py: Python<'_>, name: &str) -> PyResult<String> {
    let value = self.read(py, |all| joined(all, name))?;
    value.ok_or_else(|| PyKeyError::new_err(name.to_owned()))
  }

  fn __setitem__(&self, py: Python<'_>, name: &str, value: &str) -> PyResult<()> {
    let (name, value) = entry(name, value)?;
    self.write(py, |all| drop(all.insert(name, value)))
  }

  fn __delitem__(&self, py: Python<'_>, name: &str) -> PyResult<()> {
    let removed = self.write(py, |all| all.remove(name))?;
    removed.map_or_else(|| Err(PyKeyError::new_err(name.to_owned())), |_| Ok(()))
  }

  fn __contains__(&self, py: Python<'_>, name: &str) -> PyResult<bool> {
    self.read(py, |all| all.contains_key(name))
  }

  fn __len__(&self, py: Python<'_>) -> PyResult<usize> {
    self.read(py, HeaderMap::keys_len)
  }

  fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyIterator>> {
    PyList::new(py, self.keys(py)?)?.try_iter()
  }

  #[pyo3(signature = (name, default = None))]
  fn get(
    &self,
    py: Python<'_>,
    name: &str,
    default: Option<Py<PyAny>>,
  ) -> PyResult<Option<Py<PyAny>>> {
    match self.read(py, |all| joined(all, name))? {
      Some(value) => Ok(Some(value.into_pyobject(py)?.into_any().unbind())),
      None => Ok(default),
    }
  }

  /// Every value of `name`, in order.
  fn get_all(&self, py: Python<'_>, name: &str) -> PyResult<Vec<String>> {
    self.read(py, |all| all.get_all(name).iter().map(text).collect())
  }

  /// Adds a value next to those `name` has.
  fn add(&self, py: Python<'_>, name: &str, value: &str) -> PyResult<()> {
    let (name, value) = entry(name, value)?;
    self.write(py, |all| all.append(name, value)).map(drop)
  }

  /// The names in lowercase, each once.
  fn keys(&self, py: Python<'_>) -> PyResult<Vec<String>> {
    self.read(py, |all| {
      let names = all.keys().map(|name| name.as_str().to_owned());
      names.collect()
    })
  }

  /// `(name, value)` pairs, one for each value of a repeated header.
  fn items(&self, py: Python<'_>) -> PyResult<Vec<(String, String)>> {
    self.read(py, |all| {
      let pairs = all.iter();
      pairs
        .map(|(name, value)| (name.as_str().to_owned(), text(value)))
        .collect()
    })
  }

  fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
    Ok(format!("Headers({:?})", self.items(py)?))
  }
}

fn joined(all: &HeaderMap, name: &str) -> Option<String> {
  let mut values = all.get_all(name).iter();
  let first = text(values.next()?);
  // tako joins the cookie fields of HTTP/2, but an HTTP/1.1 client may repeat the field too.
  let separator = if name.eq_ignore_ascii_case("cookie") {
    "; "
  } else {
    ", "
  };
  Some(values.fold(first, |mut joined, value| {
    joined.push_str(separator);
    joined.push_str(&text(value));
    joined
  }))
}

pub fn text(value: &HeaderValue) -> String {
  String::from_utf8_lossy(value.as_bytes()).into_owned()
}

fn entry(name: &str, value: &str) -> PyResult<(HeaderName, HeaderValue)> {
  let Ok(name) = HeaderName::try_from(name) else {
    return Err(PyValueError::new_err(format!(
      "{name:?} is not a header name"
    )));
  };
  let Ok(value) = HeaderValue::try_from(value) else {
    let message = format!("the value of {name} has a character no header may have");
    return Err(PyValueError::new_err(message));
  };
  Ok((name, value))
}

/// Reads `{name: value}`, `(name, value)` pairs or other [`Headers`].
pub fn parse(given: &Bound<'_, PyAny>) -> PyResult<HeaderMap> {
  let py = given.py();
  if let Ok(headers) = given.cast::<Headers>() {
    return headers.get().read(py, Clone::clone);
  }
  let pairs = match given.cast::<PyDict>() {
    Ok(dict) => dict.items().into_any(),
    Err(_) => given.clone(),
  };
  let mut all = HeaderMap::new();
  for pair in pairs.try_iter()? {
    let (name, value) = pair?.extract::<(Bound<'_, PyAny>, Bound<'_, PyAny>)>()?;
    let (name, value) = entry(name.extract()?, value.extract()?)?;
    all.append(name, value);
  }
  Ok(all)
}
