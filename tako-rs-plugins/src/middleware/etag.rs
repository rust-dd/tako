//! Weak SHA-256 `ETag`s for 200 responses to GET and HEAD, answering matching conditionals
//! with 304. Bodies are buffered to hash them, so skip it on streaming routes.

use bytes::Bytes;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONTENT_LENGTH;
use http::header::ETAG;
use http::response::Parts;
use http_body::Body;
use http_body_util::BodyExt;
use http_body_util::LengthLimitError;
use http_body_util::Limited;
use sha2::Digest;
use sha2::Sha256;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

mod validators;

use self::validators::Validators;

pub struct ETag {
  max_bytes: usize,
}

impl Default for ETag {
  fn default() -> Self {
    Self::new()
  }
}

impl ETag {
  /// Creates the middleware with a 1 MiB body cap.
  pub fn new() -> Self {
    Self {
      max_bytes: 1024 * 1024,
    }
  }

  /// Caps hashing at `n` bytes. Larger bodies of known size pass through; over-cap
  /// streams become a 500. Wildcard conditionals can still return 304.
  pub fn max_bytes(mut self, n: usize) -> Self {
    self.max_bytes = n;
    self
  }
}

fn build_304(mut headers: HeaderMap) -> Response {
  headers.remove(CONTENT_LENGTH);
  let mut resp = Response::new(TakoBody::empty());
  *resp.status_mut() = StatusCode::NOT_MODIFIED;
  *resp.headers_mut() = headers;
  resp
}

/// SHA-256 so colliding bodies cannot share a validator; weak because negotiated metadata
/// such as the content type is not hashed.
fn make_etag(bytes: &[u8]) -> HeaderValue {
  const HEX: &[u8; 16] = b"0123456789abcdef";
  let mut etag = *b"W/\"................................................................\"";
  let (digits, _) = etag[3..67].as_chunks_mut::<2>();
  for (pair, byte) in digits.iter_mut().zip(Sha256::digest(bytes)) {
    *pair = [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]];
  }
  HeaderValue::from_bytes(&etag).expect("an entity tag is ASCII")
}

fn tag(asked: &Validators, mut parts: Parts, body: Bytes) -> Response {
  let etag = make_etag(&body);
  let matched = asked.matches(etag.as_bytes());
  parts.headers.insert(ETAG, etag);
  if matched {
    build_304(parts.headers)
  } else {
    Response::from_parts(parts, TakoBody::from(body))
  }
}

impl<M: Mode> Hook<M> for ETag {
  type Carry = Validators;

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<Validators, Response> {
    Ok(Validators::of(req))
  }

  fn after(&self, asked: Validators, resp: Response) -> After<M> {
    if matches!(asked, Validators::Unsafe) || resp.status() != StatusCode::OK {
      return After::Ready(resp);
    }
    if asked.not_modified(resp.headers()) {
      return After::Ready(build_304(resp.into_parts().0.headers));
    }
    if let Some(etag) = resp.headers().get(ETAG) {
      let matched = asked.matches(etag.as_bytes());
      return After::Ready(if matched {
        build_304(resp.into_parts().0.headers)
      } else {
        resp
      });
    }

    let any = asked.match_any();
    let (parts, mut body) = resp.into_parts();
    if (body.size_hint().exact()).is_some_and(|size| size as usize > self.max_bytes) {
      return After::Ready(if any {
        build_304(parts.headers)
      } else {
        Response::from_parts(parts, body)
      });
    }
    if let Some(body) = body.take_buffered() {
      return After::Ready(tag(&asked, parts, body));
    }
    // `Limited` also caps bodies that under-report their size.
    let body = Limited::new(body, self.max_bytes);
    After::later(async move {
      match body.collect().await {
        Ok(body) => tag(&asked, parts, body.to_bytes()),
        Err(error) if any && error.is::<LengthLimitError>() => build_304(parts.headers),
        Err(_) => {
          // Partially consumed, so the original body cannot be replayed.
          let mut resp = Response::new(TakoBody::empty());
          *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
          resp
        }
      }
    })
  }
}

install_hook!(ETag);
