//! HMAC-SHA256 request signatures (Stripe and GitHub webhook style), compared in constant
//! time. Without `timestamp_header`, a captured request stays replayable indefinitely.

use std::future::Future;
use std::sync::Arc;

use hmac::Hmac;
use hmac::KeyInit;
use hmac::Mac;
use http::HeaderName;
use http::StatusCode;
use sha2::Sha256;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::body::collect_up_to;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

type HmacSha256 = Hmac<Sha256>;

type Refusal = (StatusCode, &'static str);

/// Canonicalization strategy: produces the byte string that gets HMAC'd.
type CanonicalFn = Arc<dyn Fn(&http::request::Parts, &[u8]) -> Vec<u8> + Send + Sync + 'static>;

pub struct HmacSignature {
  header: HeaderName,
  /// The keyed state each request's MAC starts from.
  key: HmacSha256,
  max_body_bytes: usize,
  canonical: Option<CanonicalFn>,
  hex: bool,
  timestamp_header: Option<HeaderName>,
  max_clock_skew: std::time::Duration,
}

impl HmacSignature {
  /// Expects a hex digest in `header`; bodies are capped at 1 MiB. Panics on an empty secret.
  #[track_caller]
  pub fn new(header: HeaderName, secret: impl Into<Vec<u8>>) -> Self {
    let secret = secret.into();
    assert!(!secret.is_empty(), "the signature's secret is empty");
    Self {
      header,
      key: HmacSha256::new_from_slice(&secret).expect("HMAC takes a key of any length"),
      max_body_bytes: 1024 * 1024,
      canonical: None,
      hex: true,
      timestamp_header: None,
      max_clock_skew: std::time::Duration::from_secs(300),
    }
  }

  /// Larger bodies are rejected with 413.
  pub fn max_body_bytes(mut self, n: usize) -> Self {
    self.max_body_bytes = n;
    self
  }

  /// Replaces the default `METHOD PATH\n[timestamp\n]body`; a custom closure must sign its
  /// own freshness input (timestamp, nonce) to resist replay.
  pub fn canonical<F>(mut self, f: F) -> Self
  where
    F: Fn(&http::request::Parts, &[u8]) -> Vec<u8> + Send + Sync + 'static,
  {
    self.canonical = Some(Arc::new(f));
    self
  }

  /// Switch between hex (default) and base64 encodings of the signature.
  pub fn hex(mut self, hex: bool) -> Self {
    self.hex = hex;
    self
  }

  /// Rejects requests whose Unix-seconds timestamp in `header` is further than
  /// [`Self::max_clock_skew`] from now. The default canonicalization signs this header.
  pub fn timestamp_header(mut self, header: HeaderName) -> Self {
    self.timestamp_header = Some(header);
    self
  }

  /// Tolerance for [`Self::timestamp_header`] validation. Default 5 min.
  pub fn max_clock_skew(mut self, d: std::time::Duration) -> Self {
    self.max_clock_skew = d;
    self
  }
}

/// Feeds `METHOD PATH\n[timestamp\n]`, which the body follows.
fn sign_head(mac: &mut HmacSha256, req: &Request, timestamp_header: Option<&HeaderName>) {
  mac.update(req.method().as_str().as_bytes());
  mac.update(b" ");
  mac.update(req.uri().path().as_bytes());
  mac.update(b"\n");
  let timestamp = match timestamp_header {
    Some(name) => trimmed(req, name),
    None => ["x-timestamp", "x-signature-timestamp", "date"]
      .into_iter()
      .find_map(|name| trimmed(req, name)),
  };
  if let Some(timestamp) = timestamp {
    mac.update(timestamp.as_bytes());
    mac.update(b"\n");
  }
}

fn trimmed(req: &Request, name: impl http::header::AsHeaderName) -> Option<&str> {
  let value = req.headers().get(name)?;
  value.to_str().ok().map(str::trim)
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
  let digit = |byte: u8| char::from(byte).to_digit(16);
  let pairs = text.as_bytes().chunks(2);
  pairs
    .map(|pair| match *pair {
      [high, low] => Some((digit(high)? << 4 | digit(low)?) as u8),
      _ => None,
    })
    .collect()
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
  use base64::Engine;
  base64::engine::general_purpose::STANDARD.decode(s).ok()
}

impl HmacSignature {
  /// The signature a request carries, and the MAC to check it with, which already covers the
  /// request's head unless a closure signs it. Stale requests are refused before their body.
  fn begin(&self, req: &Request) -> Result<(Vec<u8>, HmacSha256), Refusal> {
    if let Some(header) = &self.timestamp_header {
      let Some(timestamp) = trimmed(req, header).and_then(|text| text.parse::<i64>().ok()) else {
        return Err((
          StatusCode::UNAUTHORIZED,
          "missing or malformed timestamp header",
        ));
      };
      let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
      // i128, so an attacker-chosen `i64::MIN` cannot overflow the subtraction.
      let skew = (i128::from(now) - i128::from(timestamp)).unsigned_abs();
      if skew > u128::from(self.max_clock_skew.as_secs()) {
        return Err((StatusCode::UNAUTHORIZED, "timestamp outside allowed skew"));
      }
    }
    let Some(provided) = trimmed(req, &self.header).filter(|text| !text.is_empty()) else {
      return Err((StatusCode::UNAUTHORIZED, "missing signature header"));
    };
    let provided = if self.hex {
      hex_decode(provided)
    } else {
      base64_decode(provided)
    };
    let provided = provided.ok_or((StatusCode::BAD_REQUEST, "malformed signature"))?;
    let mut mac = self.key.clone();
    if self.canonical.is_none() {
      sign_head(&mut mac, req, self.timestamp_header.as_ref());
    }
    Ok((provided, mac))
  }
}

impl<M: Mode> Middleware<M> for HmacSignature {
  fn call(&self, mut req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let begun = self.begin(&req);
    let canonical = self.canonical.clone();
    let max_body_bytes = self.max_body_bytes;
    async move {
      let (provided, mut mac) = match begun {
        Ok(begun) => begun,
        Err(refusal) => return refusal.into_response(),
      };
      let body = match collect_up_to(&mut req, Some(max_body_bytes)).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
      };
      if let Some(canonical) = canonical {
        let (parts, _) = req.into_parts();
        mac.update(&canonical(&parts, &body));
        req = Request::from_parts(parts, TakoBody::empty());
      } else {
        mac.update(&body);
      }
      // Compares in constant time.
      if mac.verify_slice(&provided).is_err() {
        return (StatusCode::UNAUTHORIZED, "signature mismatch").into_response();
      }
      *req.body_mut() = TakoBody::from(body);
      next.run(req).await
    }
  }
}
