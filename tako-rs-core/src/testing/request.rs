use std::fmt;

use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::Uri;
use http::Version;
use http::header;
use http_body::Body;
use percent_encoding::AsciiSet;
use percent_encoding::NON_ALPHANUMERIC;
use percent_encoding::utf8_percent_encode;
use serde::Serialize;

use super::TestClient;
use super::TestResponse;
use crate::body::TakoBody;
use crate::conn_info::Transport;
use crate::router::Mode;
use crate::server_support::dispatch_with_info;
use crate::types::Request;

/// What RFC 3986 leaves unreserved.
const PAIR: &AsciiSet = &NON_ALPHANUMERIC
  .remove(b'-')
  .remove(b'.')
  .remove(b'_')
  .remove(b'~');

/// A request that [`send`](Self::send) hands to the router.
#[must_use = "a request does nothing until it is sent"]
pub struct TestRequest<'a, M: Mode> {
  client: &'a TestClient<M>,
  request: Request,
}

impl<'a, M: Mode> TestRequest<'a, M> {
  pub(super) fn new(client: &'a TestClient<M>, method: Method, uri: &str) -> Self {
    let uri = uri.parse::<Uri>().expect("a valid URI");
    let host = uri
      .authority()
      .map_or("localhost", |authority| authority.as_str());
    let host = HeaderValue::from_str(host).expect("a valid host");
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let path = path.parse::<Uri>().expect("a valid path");

    let mut request = Request::new(TakoBody::empty());
    *request.method_mut() = method;
    *request.uri_mut() = path;
    *request.headers_mut() = client.headers.clone();
    request.headers_mut().entry(header::HOST).or_insert(host);
    *request.version_mut() = match client.conn.transport {
      Transport::Http2 => Version::HTTP_2,
      Transport::Http3 => Version::HTTP_3,
      _ => Version::HTTP_11,
    };
    Self { client, request }
  }

  /// Sets a header, also one that the client adds to every request.
  pub fn header<K, V>(mut self, name: K, value: V) -> Self
  where
    K: TryInto<HeaderName, Error: fmt::Debug>,
    V: TryInto<HeaderValue, Error: fmt::Debug>,
  {
    let (name, value) = super::header(name, value);
    self.request.headers_mut().insert(name, value);
    self
  }

  /// Adds pairs to the query, percent-encoded.
  pub fn query<K, V>(mut self, pairs: impl IntoIterator<Item = (K, V)>) -> Self
  where
    K: AsRef<str>,
    V: AsRef<str>,
  {
    let uri = self.request.uri();
    let mut query = uri.query().unwrap_or_default().to_owned();
    encode(&mut query, pairs);
    let uri = format!("{}?{query}", uri.path());
    *self.request.uri_mut() = uri.parse::<Uri>().expect("a valid query");
    self
  }

  /// Sends `value` as JSON.
  pub fn json<T: Serialize + ?Sized>(self, value: &T) -> Self {
    let body = serde_json::to_vec(value).expect("a value that JSON can hold");
    self.typed("application/json", body)
  }

  /// Sends pairs as a URL-encoded form.
  pub fn form<K, V>(self, pairs: impl IntoIterator<Item = (K, V)>) -> Self
  where
    K: AsRef<str>,
    V: AsRef<str>,
  {
    let mut body = String::new();
    encode(&mut body, pairs);
    self.typed("application/x-www-form-urlencoded", body)
  }

  /// Sends `body` as it is; a [`TakoBody`] can also be a stream.
  pub fn body(mut self, body: impl Into<TakoBody>) -> Self {
    *self.request.body_mut() = body.into();
    self
  }

  /// Puts a value into the request's extensions, as a server or an outer middleware would.
  pub fn extension<T: Clone + Send + Sync + 'static>(mut self, value: T) -> Self {
    self.request.extensions_mut().insert(value);
    self
  }

  /// Runs the request and returns the response as soon as its head is there.
  pub async fn send(self) -> TestResponse {
    let Self {
      client,
      mut request,
    } = self;
    let path = request.uri().path().to_owned();
    if let Some(mut line) = client.cookies.lock().line(&path) {
      if let Some(own) = request.headers().get(header::COOKIE) {
        line = format!("{}; {line}", own.to_str().expect("a readable cookie"));
      }
      let line = HeaderValue::from_str(&line).expect("cookies that fit into a header");
      request.headers_mut().insert(header::COOKIE, line);
    }
    let length = request.body().size_hint().exact();
    if let Some(length) = length
      && (length > 0
        || matches!(
          *request.method(),
          Method::POST | Method::PUT | Method::PATCH
        ))
    {
      let headers = request.headers_mut();
      headers
        .entry(header::CONTENT_LENGTH)
        .or_insert_with(|| length.into());
    }

    let response = dispatch_with_info(&client.router, request, &client.conn).await;
    let mut cookies = client.cookies.lock();
    for line in response.headers().get_all(header::SET_COOKIE) {
      if let Ok(line) = line.to_str() {
        cookies.store(line, &path);
      }
    }
    TestResponse::new(response)
  }

  fn typed(self, kind: &'static str, body: impl Into<TakoBody>) -> Self {
    let named = self.request.headers().contains_key(header::CONTENT_TYPE);
    let request = self.body(body);
    if named {
      request
    } else {
      request.header(header::CONTENT_TYPE, kind)
    }
  }
}

impl<M: Mode> fmt::Debug for TestRequest<'_, M> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("TestRequest")
      .field("request", &self.request)
      .finish_non_exhaustive()
  }
}

fn encode<K, V>(out: &mut String, pairs: impl IntoIterator<Item = (K, V)>)
where
  K: AsRef<str>,
  V: AsRef<str>,
{
  for (key, value) in pairs {
    if !out.is_empty() {
      out.push('&');
    }
    out.extend(utf8_percent_encode(key.as_ref(), PAIR));
    out.push('=');
    out.extend(utf8_percent_encode(value.as_ref(), PAIR));
  }
}
