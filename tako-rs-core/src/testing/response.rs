use bytes::Bytes;
use http::HeaderMap;
use http::StatusCode;
use http_body_util::BodyExt;
use serde::de::DeserializeOwned;

use crate::types::BoxError;
use crate::types::Response;

/// A response whose body is still to be read.
///
/// [`bytes`](Self::bytes), [`text`](Self::text) and [`json`](Self::json) read all of it and panic
/// when it fails, which fails the test.
#[derive(Debug)]
pub struct TestResponse {
  response: Response,
  trailers: Option<HeaderMap>,
}

impl TestResponse {
  pub(super) fn new(response: Response) -> Self {
    Self {
      response,
      trailers: None,
    }
  }

  pub fn status(&self) -> StatusCode {
    self.response.status()
  }

  pub fn headers(&self) -> &HeaderMap {
    self.response.headers()
  }

  /// The first value of a header; `None` also if it is not text.
  pub fn header(&self, name: &str) -> Option<&str> {
    self.headers().get(name)?.to_str().ok()
  }

  pub async fn bytes(self) -> Bytes {
    let body = self.response.into_body().collect().await;
    body.expect("a body that does not fail").to_bytes()
  }

  pub async fn text(self) -> String {
    let bytes = self.bytes().await;
    String::from_utf8(bytes.into()).expect("a body that is UTF-8")
  }

  pub async fn json<T: DeserializeOwned>(self) -> T {
    let bytes = self.bytes().await;
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
      panic!("{error} in {:?}", String::from_utf8_lossy(&bytes));
    })
  }

  /// The next piece of a streamed body, as soon as the handler sends it.
  pub async fn chunk(&mut self) -> Option<Result<Bytes, BoxError>> {
    loop {
      match self.response.body_mut().frame().await? {
        Ok(frame) => match frame.into_data() {
          Ok(data) => return Some(Ok(data)),
          Err(frame) => self.trailers = frame.into_trailers().ok(),
        },
        Err(error) => return Some(Err(error)),
      }
    }
  }

  /// The trailers, once [`chunk`](Self::chunk) has returned `None`.
  pub fn trailers(&self) -> Option<&HeaderMap> {
    self.trailers.as_ref()
  }

  /// The response as the router returned it.
  pub fn into_inner(self) -> Response {
    self.response
  }
}
