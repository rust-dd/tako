//! Reads `Cookie` and writes `Set-Cookie` headers.

use std::fmt::Write;

use http::HeaderMap;
use http::HeaderValue;
use http::header::COOKIE;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;

/// The cookies by name; the last of repeated names wins.
pub fn read<'py>(py: Python<'py>, headers: &HeaderMap) -> PyResult<Bound<'py, PyDict>> {
  let cookies = PyDict::new(py);
  for header in headers.get_all(COOKIE) {
    let header = String::from_utf8_lossy(header.as_bytes());
    for (name, value) in header.split(';').filter_map(|pair| pair.split_once('=')) {
      let value = value.trim();
      let quoted = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'));
      cookies.set_item(name.trim(), quoted.unwrap_or(value))?;
    }
  }
  Ok(cookies)
}

pub struct Cookie<'a> {
  pub name: &'a str,
  pub value: &'a str,
  pub max_age: Option<i64>,
  pub path: &'a str,
  pub domain: Option<&'a str>,
  pub secure: bool,
  pub httponly: bool,
  pub samesite: Option<&'a str>,
}

impl Cookie<'_> {
  /// The value of a `Set-Cookie` header; an error if a part would change what the others mean.
  pub fn header(&self) -> PyResult<HeaderValue> {
    if self.name.is_empty() || !self.name.bytes().all(is_token) {
      return invalid(format!("{:?} is not a cookie name", self.name));
    }
    if !self.value.bytes().all(is_cookie_octet) {
      return invalid(format!(
        "the value of the cookie {} has a space, quote, comma, semicolon, backslash or \
         non-ASCII character; encode it first",
        self.name
      ));
    }
    let mut text = format!("{}={}; Path={}", self.name, self.value, self.path);
    if let Some(domain) = self.domain {
      let _ = write!(text, "; Domain={domain}");
    }
    if [Some(self.path), self.domain].iter().flatten().any(ends) {
      return invalid("the path and domain of a cookie have no semicolon".to_owned());
    }
    if let Some(seconds) = self.max_age {
      let _ = write!(text, "; Max-Age={seconds}");
    }
    if self.secure {
      text.push_str("; Secure");
    }
    if self.httponly {
      text.push_str("; HttpOnly");
    }
    match self.samesite.map(str::to_ascii_lowercase).as_deref() {
      None => {}
      Some("lax") => text.push_str("; SameSite=Lax"),
      Some("strict") => text.push_str("; SameSite=Strict"),
      Some("none") if self.secure => text.push_str("; SameSite=None"),
      Some("none") => return invalid("samesite=\"none\" needs secure=True".to_owned()),
      Some(_) => return invalid("samesite is \"lax\", \"strict\" or \"none\"".to_owned()),
    }
    HeaderValue::try_from(text).map_err(|error| PyValueError::new_err(error.to_string()))
  }
}

fn invalid<T>(message: String) -> PyResult<T> {
  Err(PyValueError::new_err(message))
}

fn ends(attribute: &&str) -> bool {
  attribute.contains(';')
}

fn is_token(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn is_cookie_octet(byte: u8) -> bool {
  byte.is_ascii_graphic() && !b"\",;\\".contains(&byte)
}
