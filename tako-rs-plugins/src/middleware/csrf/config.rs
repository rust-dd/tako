use http::HeaderName;

use crate::check;
use crate::middleware::session::SameSite;
use crate::origin;

pub struct Csrf {
  pub(crate) cookie_name: String,
  pub(crate) header_name: HeaderName,
  pub(crate) exempt_paths: Vec<String>,
  pub(crate) secure: bool,
  pub(crate) same_site: SameSite,
  pub(crate) trusted_origins: Vec<String>,
  pub(crate) bind_to_session: bool,
  pub(crate) session_key: String,
  pub(crate) store: Option<std::sync::Arc<dyn crate::stores::CsrfTokenStore>>,
  pub(crate) single_use: bool,
  pub(crate) token_ttl: std::time::Duration,
}

impl Default for Csrf {
  fn default() -> Self {
    Self::new()
  }
}

impl Csrf {
  /// Defaults: `Secure`, `SameSite=Strict`, tokens bound to the session.
  pub fn new() -> Self {
    Self {
      cookie_name: "csrf_token".to_string(),
      header_name: HeaderName::from_static("x-csrf-token"),
      exempt_paths: Vec::new(),
      secure: true,
      same_site: SameSite::Strict,
      trusted_origins: Vec::new(),
      bind_to_session: true,
      session_key: "__csrf".to_string(),
      store: None,
      single_use: false,
      token_ttl: std::time::Duration::from_secs(3600),
    }
  }

  /// Use server-side token storage. Session middleware must run before CSRF.
  /// The default without a store is the session-bound double-submit cookie scheme.
  pub fn store(mut self, store: impl crate::stores::CsrfTokenStore) -> Self {
    self.store = Some(std::sync::Arc::new(store));
    self
  }

  /// Consume stored tokens on successful unsafe requests; defaults to false.
  pub fn single_use(mut self, enabled: bool) -> Self {
    self.single_use = enabled;
    self
  }

  /// Stored token lifetime, default one hour. Panics on zero.
  #[track_caller]
  pub fn token_ttl(mut self, ttl: std::time::Duration) -> Self {
    assert!(!ttl.is_zero(), "a CSRF token's lifetime must not be zero");
    self.token_ttl = ttl;
    self
  }

  /// Defaults to `csrf_token`. Panics on a name that browsers refuse.
  #[track_caller]
  pub fn cookie_name(mut self, name: &str) -> Self {
    self.cookie_name = check::cookie_name(name);
    self
  }

  /// Defaults to `x-csrf-token`. Panics on a name that no header can have.
  #[track_caller]
  pub fn header_name(mut self, name: &str) -> Self {
    self.header_name = check::header_name(name);
    self
  }

  /// Exempts a path and its descendants at `/` boundaries, e.g. `/webhook`.
  /// Trailing slashes are ignored. Panics on a path that does not start with `/`.
  #[track_caller]
  pub fn exempt(mut self, path: &str) -> Self {
    self.exempt_paths.push(check::path(path.to_string()));
    self
  }

  /// Toggle the cookie `Secure` flag (default true). Required when `same_site = None`.
  pub fn secure(mut self, secure: bool) -> Self {
    self.secure = secure;
    self
  }

  /// Defaults to `Strict`.
  pub fn same_site(mut self, ss: SameSite) -> Self {
    self.same_site = ss;
    self
  }

  /// Origins to accept as fallback when cookie/header verification fails.
  /// Both `Origin` and `Referer` are matched (scheme + host\[:port\]). Panics on anything
  /// else, such as a URL with a path.
  #[track_caller]
  pub fn trust_origin(mut self, origin: impl Into<String>) -> Self {
    let origin = origin.into();
    let Some(named) = origin::named(&origin) else {
      panic!("{origin:?} is not an origin such as https://app.example.com");
    };
    self.trusted_origins.push(named);
    self
  }

  /// When true (default), the token is stored in the session under
  /// [`Self::session_key`] and bound to the active session id.
  pub fn bind_to_session(mut self, bind: bool) -> Self {
    self.bind_to_session = bind;
    self
  }

  pub(crate) fn check(&self) {
    // The cookie gets `Secure` with `SameSite=None` whatever the setting.
    let secure = self.secure || self.same_site == SameSite::None;
    check::cookie(&self.cookie_name, secure, self.same_site, "/", None);
  }

  /// Defaults to `__csrf`.
  pub fn session_key(mut self, k: &str) -> Self {
    self.session_key = k.to_string();
    self
  }
}
