//! Requests to a router without a server or a socket, for the tests of an application.
//!
//! [`TestClient`] runs a request through the routes, middleware, plugins and extractors of a
//! router, as a server does. What a server adds is not there: framing, TLS, limits of the
//! connection, and the `500` for a handler that panics; here the panic reaches the test.
//!
//! # Examples
//!
//! ```rust
//! use tako::extractors::json::Json;
//! use tako::router::Router;
//! use tako::testing::TestClient;
//!
//! fn app() -> Router {
//!   let mut router = Router::new();
//!   router.post("/double", |Json(n): Json<u32>| async move { Json(n * 2) });
//!   router
//! }
//!
//! # tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
//! let client = TestClient::new(app());
//! let response = client.post("/double").json(&21).send().await;
//! assert_eq!(response.status(), 200);
//! assert_eq!(response.json::<u32>().await, 42);
//! # });
//! ```

use std::fmt;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::Arc;

use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use parking_lot::Mutex;

use crate::conn_info::ConnInfo;
use crate::router::Mode;
use crate::router::Router;
use crate::router::Shared;

mod cookies;
mod request;
mod response;

pub use request::TestRequest;
pub use response::TestResponse;

/// Sends requests to a router in this process and keeps the cookies of the responses.
///
/// Its methods panic when a request cannot be built, which fails the test.
pub struct TestClient<M: Mode = Shared> {
  router: Arc<Router<M>>,
  conn: ConnInfo,
  headers: HeaderMap,
  cookies: Mutex<cookies::Jar>,
}

impl<M: Mode> TestClient<M> {
  /// # Panics
  ///
  /// If a plugin of the router fails to set up, or a route needs state that no router holds.
  /// Both also keep a server from starting.
  pub fn new(router: Router<M>) -> Self {
    #[cfg(feature = "plugins")]
    if let Err(error) = router.setup_plugins_once() {
      panic!("{error}");
    }
    if let Err(error) = router.check_state() {
      panic!("{error}");
    }
    Self {
      router: Arc::new(router),
      conn: ConnInfo::tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, 50_000))),
      headers: HeaderMap::new(),
      cookies: Mutex::default(),
    }
  }

  /// A client of the same application without the cookies of this one, for a second user.
  #[must_use]
  pub fn another(&self) -> Self {
    Self {
      router: self.router.clone(),
      conn: self.conn.clone(),
      headers: self.headers.clone(),
      cookies: Mutex::default(),
    }
  }

  /// The connection that handlers and middleware see: HTTP/1.1 from `127.0.0.1` by default.
  #[must_use]
  pub fn conn_info(mut self, conn: ConnInfo) -> Self {
    self.conn = conn;
    self
  }

  /// Adds a header to every request.
  #[must_use]
  pub fn header<K, V>(mut self, name: K, value: V) -> Self
  where
    K: TryInto<HeaderName, Error: fmt::Debug>,
    V: TryInto<HeaderValue, Error: fmt::Debug>,
  {
    let (name, value) = header(name, value);
    self.headers.append(name, value);
    self
  }

  /// A request to `uri`, a path with or without a query, or a full URL whose host is sent.
  pub fn request(&self, method: Method, uri: &str) -> TestRequest<'_, M> {
    TestRequest::new(self, method, uri)
  }

  pub fn get(&self, uri: &str) -> TestRequest<'_, M> {
    self.request(Method::GET, uri)
  }

  pub fn head(&self, uri: &str) -> TestRequest<'_, M> {
    self.request(Method::HEAD, uri)
  }

  pub fn post(&self, uri: &str) -> TestRequest<'_, M> {
    self.request(Method::POST, uri)
  }

  pub fn put(&self, uri: &str) -> TestRequest<'_, M> {
    self.request(Method::PUT, uri)
  }

  pub fn patch(&self, uri: &str) -> TestRequest<'_, M> {
    self.request(Method::PATCH, uri)
  }

  pub fn delete(&self, uri: &str) -> TestRequest<'_, M> {
    self.request(Method::DELETE, uri)
  }

  /// The value of a cookie that a response has set and no later one removed.
  pub fn cookie(&self, name: &str) -> Option<String> {
    self.cookies.lock().get(name)
  }

  /// Sends a cookie with every later request.
  pub fn set_cookie(&self, name: &str, value: &str) {
    self.cookies.lock().set(name, value, "/");
  }

  pub fn clear_cookies(&self) {
    *self.cookies.lock() = cookies::Jar::default();
  }
}

impl<M: Mode> fmt::Debug for TestClient<M> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("TestClient")
      .field("conn", &self.conn)
      .field("headers", &self.headers)
      .finish_non_exhaustive()
  }
}

fn header<K, V>(name: K, value: V) -> (HeaderName, HeaderValue)
where
  K: TryInto<HeaderName, Error: fmt::Debug>,
  V: TryInto<HeaderValue, Error: fmt::Debug>,
{
  let name = name.try_into().expect("a valid header name");
  let value = value.try_into().expect("a valid header value");
  (name, value)
}
