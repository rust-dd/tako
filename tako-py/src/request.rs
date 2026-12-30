//! The request a Python handler sees; every part becomes a Python object on first use.

use std::net::SocketAddr;
use std::sync::OnceLock;

use bytes::Bytes;
use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use http::Uri;
use http::Version;
use http::header::CONTENT_TYPE;
use pyo3::PyTraverseError;
use pyo3::PyVisit;
use pyo3::exceptions::PyRecursionError;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::PyBytes;
use pyo3::types::PyDict;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::Ready;
use tako_rs_core::extractors::body::BodyReadError;
use tako_rs_core::extractors::body::collect_body;
use tako_rs_core::extractors::params::PathParams;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use crate::cookies;
use crate::headers::Headers;

/// A request with its whole body, as the network threads hand it over.
pub struct Incoming {
  method: Method,
  uri: Uri,
  version: Version,
  headers: HeaderMap,
  params: Option<PathParams>,
  client: Option<SocketAddr>,
  body: Bytes,
  /// The `Allow` header, if the path has a route but not for this method.
  pub allow: Option<HeaderValue>,
}

impl<'a> FromRequest<'a> for Incoming {
  type Error = Response;

  const ENTRIES: Entries = Entries::BODY_LIMIT
    .union(Entries::CONN)
    .union(Entries::PARAMS);
  const READY: Ready = Ready::IfBuffered;

  async fn from_request(req: &'a mut Request) -> Result<Self, Response> {
    let body = collect_body(req).await.map_err(|error| refusal(&error))?;
    let (mut parts, _) = std::mem::take(req).into_parts();
    let info = parts.extensions.get::<ConnInfo>();
    Ok(Self {
      method: parts.method,
      uri: parts.uri,
      version: parts.version,
      headers: parts.headers,
      client: info.and_then(|info| info.peer.as_socket().copied()),
      params: parts.extensions.remove(),
      body,
      allow: None,
    })
  }
}

/// The answer to a body that is too large, too slow or broken, in the form of `HTTPError`.
fn refusal(error: &BodyReadError) -> Response {
  let detail = match error {
    BodyReadError::Read(_) => "failed to read the request body".to_owned(),
    error => error.to_string(),
  };
  let mut response = error.respond(format!(r#"{{"detail":"{detail}"}}"#));
  let json = HeaderValue::from_static("application/json");
  response.headers_mut().insert(CONTENT_TYPE, json);
  response
}

#[pyclass(frozen, name = "Request", module = "tako")]
pub struct PyRequest {
  incoming: Incoming,
  params: PyOnceLock<Py<PyDict>>,
  query: PyOnceLock<Py<PyDict>>,
  cookies: PyOnceLock<Py<PyDict>>,
  body: PyOnceLock<Py<PyBytes>>,
  state: OnceLock<Py<PyDict>>,
}

impl PyRequest {
  pub fn new(incoming: Incoming) -> Self {
    Self {
      incoming,
      params: PyOnceLock::new(),
      query: PyOnceLock::new(),
      cookies: PyOnceLock::new(),
      body: PyOnceLock::new(),
      state: OnceLock::new(),
    }
  }

  pub fn header_map(&self) -> &HeaderMap {
    &self.incoming.headers
  }

  fn query_pairs(&self) -> form_urlencoded::Parse<'_> {
    form_urlencoded::parse(self.incoming.uri.query().unwrap_or_default().as_bytes())
  }
}

#[pymethods]
impl PyRequest {
  #[getter]
  fn method(&self) -> &str {
    self.incoming.method.as_str()
  }

  /// The path and the query string as they were sent.
  #[getter]
  fn url(&self) -> &str {
    let url = self.incoming.uri.path_and_query();
    url.map_or("/", |url| url.as_str())
  }

  /// The path without the query string, as it was sent.
  #[getter]
  fn path(&self) -> &str {
    self.incoming.uri.path()
  }

  /// `"1.0"`, `"1.1"`, `"2"` or `"3"`.
  #[getter]
  fn http_version(&self) -> &'static str {
    match self.incoming.version {
      Version::HTTP_10 => "1.0",
      Version::HTTP_2 => "2",
      Version::HTTP_3 => "3",
      _ => "1.1",
    }
  }

  /// The host and port of the other end of the connection.
  #[getter]
  fn client(&self) -> Option<(String, u16)> {
    let client = self.incoming.client?;
    Some((client.ip().to_string(), client.port()))
  }

  /// The path parameters, percent-decoded.
  #[getter]
  fn params<'py>(&self, py: Python<'py>) -> PyResult<&Bound<'py, PyDict>> {
    let params = self.params.get_or_try_init(py, || {
      let params = PyDict::new(py);
      if let Some(PathParams(found)) = &self.incoming.params {
        for (name, value) in found {
          params.set_item(&**name, value)?;
        }
      }
      PyResult::Ok(params.unbind())
    })?;
    Ok(params.bind(py))
  }

  /// The query parameters, decoded; the last of repeated names wins.
  #[getter]
  fn query<'py>(&self, py: Python<'py>) -> PyResult<&Bound<'py, PyDict>> {
    let query = self.query.get_or_try_init(py, || {
      let params = PyDict::new(py);
      for (name, value) in self.query_pairs() {
        params.set_item(&*name, &*value)?;
      }
      PyResult::Ok(params.unbind())
    })?;
    Ok(query.bind(py))
  }

  /// Every value of the query parameter `name`, in order.
  fn query_all(&self, name: &str) -> Vec<String> {
    let pairs = self.query_pairs().filter(|(key, _)| key == name);
    pairs.map(|(_, value)| value.into_owned()).collect()
  }

  #[getter]
  fn headers(slf: Bound<'_, Self>) -> Headers {
    Headers::of_request(slf)
  }

  #[getter]
  fn cookies<'py>(&self, py: Python<'py>) -> PyResult<&Bound<'py, PyDict>> {
    let cookies = self.cookies.get_or_try_init(py, || {
      cookies::read(py, &self.incoming.headers).map(Bound::unbind)
    })?;
    Ok(cookies.bind(py))
  }

  /// A dict for what middleware hands to the handler, such as the user.
  #[getter]
  fn state<'py>(&self, py: Python<'py>) -> &Bound<'py, PyDict> {
    if let Some(state) = self.state.get() {
      return state.bind(py);
    }
    let state = PyDict::new(py).unbind();
    self.state.get_or_init(|| state).bind(py)
  }

  #[getter]
  fn body<'py>(&self, py: Python<'py>) -> &Bound<'py, PyBytes> {
    (self.body)
      .get_or_init(py, || PyBytes::new(py, &self.incoming.body).unbind())
      .bind(py)
  }

  /// The body as text; one that is not UTF-8 raises `HTTPError(400)`.
  fn text(&self, py: Python<'_>) -> PyResult<&str> {
    std::str::from_utf8(&self.incoming.body)
      .map_err(|_| bad_request(py, "the request body is not valid UTF-8".to_owned(), None))
  }

  /// The body parsed as JSON; one that is not JSON raises `HTTPError(400)`.
  fn json<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
    crate::json::loads(self.body(py).as_any()).map_err(|error| {
      if !error.is_instance_of::<PyValueError>(py) && !error.is_instance_of::<PyRecursionError>(py)
      {
        return error;
      }
      let detail = format!("the request body is not valid JSON: {}", error.value(py));
      bad_request(py, detail, Some(error))
    })
  }

  /// The methods the path has routes for, if this one is not among them.
  #[getter]
  fn _allow(&self) -> Option<&str> {
    self.incoming.allow.as_ref()?.to_str().ok()
  }

  fn __repr__(&self) -> String {
    format!("<Request {} {}>", self.method(), self.url())
  }

  fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
    // Only what handlers put there can lead back to the request.
    visit.call(self.state.get())
  }
}

fn bad_request(py: Python<'_>, detail: String, cause: Option<PyErr>) -> PyErr {
  static HTTP_ERROR: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
  let kind = HTTP_ERROR.import(py, "tako.errors", "HTTPError");
  match kind.and_then(|kind| kind.call1((400, detail))) {
    Ok(error) => {
      let error = PyErr::from_value(error);
      error.set_cause(py, cause);
      error
    }
    Err(error) => error,
  }
}
