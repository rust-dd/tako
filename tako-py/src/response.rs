//! What a Python handler returns, as a tako response.

use std::sync::Arc;

use bytes::Bytes;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use http::header::SET_COOKIE;
use pyo3::PyTraverseError;
use pyo3::PyVisit;
use pyo3::exceptions::PyValueError;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::PyBytes;
use pyo3::types::PyDict;
use pyo3::types::PyIterator;
use pyo3::types::PyString;
use tako_rs_core::body::TakoBody;
use tako_rs_core::types::Response;

use crate::cookies::Cookie;
use crate::endpoint::Endpoint;
use crate::headers;
use crate::headers::Headers;
use crate::lanes::Lanes;
use crate::stream::Feed;

/// Larger `bytes` bodies are sent from Python's memory instead of a copy.
const COPY_LIMIT: usize = 16 * 1024;

const TEXT: HeaderValue = HeaderValue::from_static("text/plain; charset=utf-8");
const BINARY: HeaderValue = HeaderValue::from_static("application/octet-stream");
const JSON: HeaderValue = HeaderValue::from_static("application/json");

/// `Response(body, status, headers)`; the body is anything a handler may return.
#[pyclass(name = "Response", module = "tako")]
pub struct PyResponse {
  #[pyo3(get, set)]
  body: Py<PyAny>,
  status: StatusCode,
  pub headers: HeaderMap,
}

#[pymethods]
impl PyResponse {
  #[new]
  #[pyo3(signature = (body = None, status = 200, headers = None))]
  fn new(
    py: Python<'_>,
    body: Option<Py<PyAny>>,
    status: u16,
    headers: Option<&Bound<'_, PyAny>>,
  ) -> PyResult<Self> {
    Ok(Self {
      body: body.unwrap_or_else(|| py.None()),
      status: final_status(status)?,
      headers: headers.map(headers::parse).transpose()?.unwrap_or_default(),
    })
  }

  #[getter]
  fn status(&self) -> u16 {
    self.status.as_u16()
  }

  #[setter]
  fn set_status(&mut self, status: u16) -> PyResult<()> {
    self.status = final_status(status)?;
    Ok(())
  }

  #[getter]
  fn headers(slf: Bound<'_, Self>) -> Headers {
    Headers::of_response(slf)
  }

  #[setter]
  fn set_headers(slf: Bound<'_, Self>, headers: &Bound<'_, PyAny>) -> PyResult<()> {
    let headers = headers::parse(headers)?;
    slf.try_borrow_mut()?.headers = headers;
    Ok(())
  }

  /// Adds a `set-cookie` header; `max_age=0` deletes the cookie.
  #[pyo3(signature = (
    name, value, *, max_age = None, path = "/", domain = None, secure = false, httponly = false,
    samesite = "lax",
  ))]
  #[expect(clippy::too_many_arguments, reason = "they are keywords in Python")]
  fn set_cookie(
    &mut self,
    name: &str,
    value: &str,
    max_age: Option<i64>,
    path: &str,
    domain: Option<&str>,
    secure: bool,
    httponly: bool,
    samesite: Option<&str>,
  ) -> PyResult<()> {
    let cookie = Cookie {
      name,
      value,
      max_age,
      path,
      domain,
      secure,
      httponly,
      samesite,
    };
    self.headers.append(SET_COOKIE, cookie.header()?);
    Ok(())
  }

  fn __repr__(&self) -> String {
    format!("<Response {}>", self.status.as_u16())
  }

  fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
    visit.call(&self.body)
  }

  fn __clear__(&mut self, py: Python<'_>) {
    self.body = py.None();
  }
}

/// A 1xx status announces another response, which a handler cannot send.
fn final_status(status: u16) -> PyResult<StatusCode> {
  let valid = StatusCode::from_u16(status).ok();
  valid
    .filter(|status| !status.is_informational())
    .ok_or_else(|| PyValueError::new_err(format!("the status is 200 to 999, not {status}")))
}

/// What a handler returned as a `Response`, whose body is still the value itself.
#[pyfunction]
pub fn respond<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyResponse>> {
  if let Ok(response) = value.cast::<PyResponse>() {
    return Ok(response.clone());
  }
  let response = PyResponse {
    status: implied_status(value),
    body: value.clone().unbind(),
    headers: HeaderMap::new(),
  };
  Bound::new(value.py(), response)
}

fn implied_status(value: &Bound<'_, PyAny>) -> StatusCode {
  if value.is_none() {
    StatusCode::NO_CONTENT
  } else {
    StatusCode::OK
  }
}

/// `str` is text, `bytes` binary, `None` empty with 204, an iterator a stream, and everything
/// else JSON.
pub fn convert(
  value: &Bound<'_, PyAny>,
  endpoint: &Arc<Endpoint>,
  lanes: &Arc<Lanes>,
) -> PyResult<Response> {
  if let Ok(given) = value.cast::<PyResponse>() {
    let given = given.try_borrow()?;
    let (body, kind) = payload(given.body.bind(value.py()), endpoint, lanes)?;
    let mut response = Response::new(body);
    *response.status_mut() = given.status;
    *response.headers_mut() = given.headers.clone();
    if let Some(kind) = kind {
      response.headers_mut().entry(CONTENT_TYPE).or_insert(kind);
    }
    return Ok(response);
  }
  let (body, kind) = payload(value, endpoint, lanes)?;
  let mut response = Response::new(body);
  *response.status_mut() = implied_status(value);
  if let Some(kind) = kind {
    response.headers_mut().insert(CONTENT_TYPE, kind);
  }
  Ok(response)
}

/// The body and its content type, which a stream leaves to the handler.
fn payload(
  value: &Bound<'_, PyAny>,
  endpoint: &Arc<Endpoint>,
  lanes: &Arc<Lanes>,
) -> PyResult<(TakoBody, Option<HeaderValue>)> {
  if let Ok(text) = value.cast::<PyString>() {
    return Ok((TakoBody::from(text.to_str()?), Some(TEXT)));
  }
  if let Ok(data) = value.cast::<PyBytes>() {
    return Ok((binary(data), Some(BINARY)));
  }
  if value.is_none() {
    return Ok((TakoBody::empty(), None));
  }
  if !value.is_instance_of::<PyDict>() {
    if let Ok(chunks) = value.cast::<PyIterator>() {
      let body = Feed::from_sync(chunks.clone().unbind(), endpoint, lanes);
      return Ok((TakoBody::new(body), None));
    }
    if value.hasattr(intern!(value.py(), "__aiter__"))? {
      let body = Feed::from_async(value.clone().unbind(), endpoint, lanes);
      return Ok((TakoBody::new(body), None));
    }
  }
  let encoded = crate::json::dumps(value)?;
  Ok((binary(encoded.cast::<PyBytes>()?), Some(JSON)))
}

fn binary(data: &Bound<'_, PyBytes>) -> TakoBody {
  if data.as_bytes().len() <= COPY_LIMIT {
    TakoBody::from(data.as_bytes().to_vec())
  } else {
    TakoBody::from(shared(data))
  }
}

pub fn shared(data: &Bound<'_, PyBytes>) -> Bytes {
  if data.as_bytes().len() <= COPY_LIMIT {
    Bytes::copy_from_slice(data.as_bytes())
  } else {
    Bytes::from_owner(PyBackedBytes::from(data.clone()))
  }
}

/// The answer to a handler that raised, or whose thread is gone.
pub fn failure() -> Response {
  error(
    StatusCode::INTERNAL_SERVER_ERROR,
    r#"{"detail":"Internal Server Error"}"#,
  )
}

/// The answer to a path without a route.
pub fn not_found() -> Response {
  error(StatusCode::NOT_FOUND, r#"{"detail":"Not Found"}"#)
}

fn error(status: StatusCode, body: &'static str) -> Response {
  let mut response = Response::new(TakoBody::from(body));
  *response.status_mut() = status;
  response.headers_mut().insert(CONTENT_TYPE, JSON);
  response
}
