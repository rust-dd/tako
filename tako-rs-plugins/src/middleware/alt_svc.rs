//! Advertise an alternate HTTP service on HTTP/1 and HTTP/2 responses.

use std::time::Duration;

use http::HeaderValue;
use http::Version;
use http::header;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use crate::per_thread::PerThreadValue;

/// Attach an `Alt-Svc` advertisement without replacing an explicit response value.
///
/// The advertised endpoint must already be running and serve the same origin.
#[derive(Clone)]
pub struct AltSvc {
  value: PerThreadValue,
}

impl AltSvc {
  /// Advertise HTTP/3 on the same host at `port` for the given cache lifetime.
  pub fn h3(port: u16, max_age: Duration) -> Self {
    Self::new(
      format!("h3=\":{port}\"; ma={}", max_age.as_secs())
        .parse()
        .expect("valid HTTP/3 advertisement"),
    )
  }

  /// Use a custom advertisement, or `clear` to invalidate cached alternatives.
  pub fn new(value: HeaderValue) -> Self {
    Self {
      value: PerThreadValue::new(value),
    }
  }
}

impl<M: Mode> Hook<M> for AltSvc {
  /// Whether the request came over a protocol to upgrade from.
  type Carry = bool;

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, request: &mut Request) -> Result<bool, Response> {
    Ok(request.version() != Version::HTTP_3)
  }

  fn after(&self, advertised: bool, mut response: Response) -> After<M> {
    if advertised {
      (response.headers_mut())
        .entry(header::ALT_SVC)
        .or_insert_with(|| self.value.get());
    }
    After::Ready(response)
  }
}

install_hook!(AltSvc);
