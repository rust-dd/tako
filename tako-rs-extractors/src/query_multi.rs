//! Query strings parsed with `serde_html_form`, so repeated keys fill `Vec` fields.

use std::borrow::Cow;

use http::StatusCode;
use http::request::Parts;
use serde::de::DeserializeOwned;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::FromRequestParts;
use tako_rs_core::extractors::Ready;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Request;

use crate::urlencoded;

/// The query string as `T`, with the CSV splitting of any [`QueryMultiOptions`] in the
/// request extensions.
///
/// # Examples
///
/// ```rust,ignore
/// use serde::Deserialize;
/// use tako::extractors::query_multi::QueryMulti;
///
/// #[derive(Deserialize)]
/// struct Filter {
///   tag: Vec<String>,
///   sort: Option<String>,
/// }
///
/// // ?tag=a&tag=b&sort=date
/// async fn handler(QueryMulti(f): QueryMulti<Filter>) -> String {
///   format!("tags={:?}, sort={:?}", f.tag, f.sort)
/// }
/// ```
pub struct QueryMulti<T>(pub T);

tako_rs_core::validate_inner!(QueryMulti<T>, 0);

/// Keys whose form-decoded values are split on commas before deserialization.
/// `+` becomes a space, `%2B` stays a plus, and `%2C` becomes a separator.
#[derive(Debug, Clone, Default)]
pub struct QueryMultiOptions {
  csv_keys: Vec<&'static str>,
}

impl QueryMultiOptions {
  /// Splits `key=a,b` into `key=a&key=b`.
  pub fn csv_key(mut self, key: &'static str) -> Self {
    self.csv_keys.push(key);
    self
  }

  /// Compares decoded keys, so `ta%67s` matches `tags`, and splits at `%2C` as at `,`.
  fn rewrite<'a>(&self, query: &'a str) -> Cow<'a, str> {
    if self.csv_keys.is_empty() {
      return Cow::Borrowed(query);
    }
    let mut out = String::with_capacity(2 * query.len());
    let mut push = |name: &str, value: &str| {
      if !out.is_empty() {
        out.push('&');
      }
      out.extend([name, "=", value]);
    };
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
      let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
      if self.csv_keys.contains(&&*urlencoded::decode(name)) {
        let parts = value.split(',').flat_map(|part| part.split("%2C"));
        for part in parts.flat_map(|part| part.split("%2c")) {
          push(name, part);
        }
      } else {
        push(name, value);
      }
    }
    Cow::Owned(out)
  }
}

/// Rejection of [`QueryMulti`]; responds 400.
#[derive(Debug)]
#[non_exhaustive]
pub enum QueryMultiError {
  DeserializationError(String),
}

impl std::fmt::Display for QueryMultiError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::DeserializationError(error) => write!(f, "failed to deserialize query: {error}"),
    }
  }
}

impl std::error::Error for QueryMultiError {}

impl Responder for QueryMultiError {
  fn into_response(self) -> tako_rs_core::types::Response {
    tako_rs_core::responder::FrameworkGenerated::mark(
      (StatusCode::BAD_REQUEST, self.to_string()).into_response(),
    )
  }
}

fn parse<T: DeserializeOwned>(
  query: &str,
  options: Option<&QueryMultiOptions>,
) -> Result<T, QueryMultiError> {
  let query = options.map_or(Cow::Borrowed(query), |options| options.rewrite(query));
  serde_html_form::from_str::<T>(&query)
    .map_err(|e| QueryMultiError::DeserializationError(e.to_string()))
}

impl<'a, T> FromRequest<'a> for QueryMulti<T>
where
  T: DeserializeOwned + Send + 'a,
{
  type Error = QueryMultiError;
  const ENTRIES: Entries = Entries::NONE;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    let query = req.uri().query().unwrap_or("");
    let options = req.extensions().get::<QueryMultiOptions>();
    futures_util::future::ready(parse::<T>(query, options).map(QueryMulti))
  }
}

impl<'a, T> FromRequestParts<'a> for QueryMulti<T>
where
  T: DeserializeOwned + Send + 'a,
{
  type Error = QueryMultiError;
  const ENTRIES: Entries = Entries::NONE;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    let query = parts.uri.query().unwrap_or("");
    let options = parts.extensions.get::<QueryMultiOptions>();
    futures_util::future::ready(parse::<T>(query, options).map(QueryMulti))
  }
}

#[cfg(test)]
mod tests {
  use serde::Deserialize;

  use super::*;

  #[derive(Debug, Deserialize, PartialEq)]
  struct Filter {
    #[serde(rename = "ta g")]
    tags: Vec<String>,
  }

  #[test]
  fn csv_decodes_form_components_before_splitting_commas() {
    let query = "ta+g=hello+world,x&ta%20g=a+b,%2B&ta+g=c%2Cd&ta%20g=%2B+%2B";
    let parsed: Filter = parse(query, Some(&QueryMultiOptions::default().csv_key("ta g"))).unwrap();
    assert_eq!(
      parsed.tags,
      ["hello world", "x", "a b", "+", "c", "d", "+ +"]
    );
  }

  #[test]
  fn ordinary_form_values_keep_commas_and_decode_plus_once() {
    let query = "ta+g=hello+world,x&ta%20g=%2B%20%2C";
    for opts in [
      QueryMultiOptions::default(),
      QueryMultiOptions::default().csv_key("other"),
    ] {
      let parsed: Filter = parse(query, Some(&opts)).unwrap();
      assert_eq!(parsed.tags, ["hello world,x", "+ ,"]);
    }
  }
}
