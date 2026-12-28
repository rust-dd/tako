//! `nosniff`, `X-Frame-Options: DENY` and a strict referrer policy by default; HSTS, CSP and
//! cross-origin policies are opt-in. `X-XSS-Protection` is omitted: browsers ignore it.

use std::future::Future;
use std::pin::Pin;

use http::HeaderName;
use http::HeaderValue;
use http::header;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::middleware::from_hook;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use crate::per_thread::PerThreadValue;

/// Per-request nonce inserted into request extensions by [`SecurityHeaders::csp_with_nonce`]
/// and [`SecurityHeaders::csp_report_only`].
///
/// ```rust,ignore
/// let nonce = req.extensions().get::<CspNonce>().expect("CSP middleware mounted").0.clone();
/// let html = format!(r#"<script nonce="{nonce}">…</script>"#);
/// ```
#[derive(Debug, Clone)]
pub struct CspNonce(pub String);

enum CspMode {
  Static(HeaderValue),
  WithNonce { template: String, report_only: bool },
}

/// Methods taking `&'static str` panic when the value is not a valid header value.
pub struct SecurityHeaders {
  frame_options: HeaderValue,
  hsts: bool,
  hsts_max_age: u64,
  hsts_include_subdomains: bool,
  hsts_preload: bool,
  /// The `Strict-Transport-Security` value the four `hsts` settings make.
  hsts_value: Option<PerThreadValue>,
  referrer_policy: HeaderValue,
  csp: Option<CspMode>,
  coop: Option<HeaderValue>,
  coep: Option<HeaderValue>,
  corp: Option<HeaderValue>,
  permissions_policy: Option<HeaderValue>,
}

impl Default for SecurityHeaders {
  fn default() -> Self {
    Self::new()
  }
}

impl SecurityHeaders {
  pub fn new() -> Self {
    Self {
      frame_options: HeaderValue::from_static("DENY"),
      hsts: false,
      hsts_max_age: 31_536_000,
      hsts_include_subdomains: true,
      hsts_preload: false,
      hsts_value: None,
      referrer_policy: HeaderValue::from_static("strict-origin-when-cross-origin"),
      csp: None,
      coop: None,
      coep: None,
      corp: None,
      permissions_policy: None,
    }
  }

  /// Defaults to `DENY`.
  pub fn frame_options(mut self, value: &'static str) -> Self {
    self.frame_options = HeaderValue::from_static(value);
    self
  }

  /// Off by default; once on, `includeSubDomains` is sent unless disabled.
  pub fn hsts(mut self, enable: bool) -> Self {
    self.hsts = enable;
    self.refresh_hsts();
    self
  }

  /// Seconds; defaults to one year.
  pub fn hsts_max_age(mut self, seconds: u64) -> Self {
    self.hsts_max_age = seconds;
    self.refresh_hsts();
    self
  }

  /// Defaults to true.
  pub fn hsts_include_subdomains(mut self, on: bool) -> Self {
    self.hsts_include_subdomains = on;
    self.refresh_hsts();
    self
  }

  /// Defaults to false. The preload list requires `max-age >= 31536000` and
  /// `includeSubDomains`.
  pub fn hsts_preload(mut self, on: bool) -> Self {
    self.hsts_preload = on;
    self.refresh_hsts();
    self
  }

  /// Defaults to `strict-origin-when-cross-origin`.
  pub fn referrer_policy(mut self, value: &'static str) -> Self {
    self.referrer_policy = HeaderValue::from_static(value);
    self
  }

  /// Emits a static `Content-Security-Policy` header.
  pub fn csp(mut self, value: &'static str) -> Self {
    self.csp = Some(CspMode::Static(HeaderValue::from_static(value)));
    self
  }

  /// Replaces `{nonce}` in `template` with a fresh nonce per request, also exposed as
  /// [`CspNonce`]; a result that is not a valid header value is not sent.
  pub fn csp_with_nonce(mut self, template: impl Into<String>) -> Self {
    self.csp = Some(CspMode::WithNonce {
      template: template.into(),
      report_only: false,
    });
    self
  }

  /// Same as [`Self::csp_with_nonce`], but emit `Content-Security-Policy-Report-Only`.
  pub fn csp_report_only(mut self, template: impl Into<String>) -> Self {
    self.csp = Some(CspMode::WithNonce {
      template: template.into(),
      report_only: true,
    });
    self
  }

  pub fn coop(mut self, value: &'static str) -> Self {
    self.coop = Some(HeaderValue::from_static(value));
    self
  }

  pub fn coep(mut self, value: &'static str) -> Self {
    self.coep = Some(HeaderValue::from_static(value));
    self
  }

  pub fn corp(mut self, value: &'static str) -> Self {
    self.corp = Some(HeaderValue::from_static(value));
    self
  }

  pub fn permissions_policy(mut self, value: &'static str) -> Self {
    self.permissions_policy = Some(HeaderValue::from_static(value));
    self
  }

  fn refresh_hsts(&mut self) {
    self.hsts_value = self.hsts.then(|| {
      let mut buf = format!("max-age={}", self.hsts_max_age);
      if self.hsts_include_subdomains {
        buf.push_str("; includeSubDomains");
      }
      if self.hsts_preload {
        buf.push_str("; preload");
      }
      PerThreadValue::new(HeaderValue::from_str(&buf).expect("valid HSTS header"))
    });
  }
}

fn rand_nonce() -> String {
  // 18 bytes encode to 24 base64 chars; UUID v4 fixes 6 bits, leaving 138 random ones.
  use base64::Engine;

  let u1 = uuid::Uuid::new_v4().into_bytes();
  let u2 = uuid::Uuid::new_v4().into_bytes();
  let mut buf = [0u8; 18];
  buf[..16].copy_from_slice(&u1);
  buf[16..].copy_from_slice(&u2[..2]);
  base64::engine::general_purpose::STANDARD_NO_PAD.encode(buf)
}

const COOP: HeaderName = HeaderName::from_static("cross-origin-opener-policy");
const COEP: HeaderName = HeaderName::from_static("cross-origin-embedder-policy");
const CORP: HeaderName = HeaderName::from_static("cross-origin-resource-policy");
const PERMISSIONS: HeaderName = HeaderName::from_static("permissions-policy");

impl<M: Mode> Hook<M> for SecurityHeaders {
  /// The policy with this request's nonce.
  type Carry = Option<Box<HeaderValue>>;

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<Self::Carry, Response> {
    let Some(CspMode::WithNonce { template, .. }) = &self.csp else {
      return Ok(None);
    };
    let nonce = rand_nonce();
    let value = template.replace("{nonce}", &nonce);
    req.extensions_mut().insert(CspNonce(nonce));
    Ok(HeaderValue::from_str(&value).ok().map(Box::new))
  }

  fn after(&self, nonce_policy: Self::Carry, mut response: Response) -> After<M> {
    let headers = response.headers_mut();
    headers.insert(
      header::X_CONTENT_TYPE_OPTIONS,
      HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, self.frame_options.clone());
    headers.insert(header::REFERRER_POLICY, self.referrer_policy.clone());
    if let Some(hsts) = &self.hsts_value {
      headers.insert(header::STRICT_TRANSPORT_SECURITY, hsts.get());
    }
    match (&self.csp, nonce_policy) {
      (Some(CspMode::Static(policy)), _) => {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy.clone());
      }
      (Some(CspMode::WithNonce { report_only, .. }), Some(policy)) => {
        let name = if *report_only {
          header::CONTENT_SECURITY_POLICY_REPORT_ONLY
        } else {
          header::CONTENT_SECURITY_POLICY
        };
        headers.insert(name, *policy);
      }
      _ => {}
    }
    for (name, value) in [
      (COOP, &self.coop),
      (COEP, &self.coep),
      (CORP, &self.corp),
      (PERMISSIONS, &self.permissions_policy),
    ] {
      if let Some(value) = value {
        headers.insert(name, value.clone());
      }
    }
    After::Ready(response)
  }
}

impl<M: Mode> Storable<M> for SecurityHeaders {
  fn into_step(self) -> Step<M> {
    Step::hook(self)
  }
}

impl IntoMiddleware for SecurityHeaders {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    from_hook(self)
  }
}
