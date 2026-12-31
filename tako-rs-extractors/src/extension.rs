//! `Extension<T>`: a clone of the `T` that middleware put into the request extensions.
//!
//! # Examples
//!
//! ```rust,no_run
//! use tako::extractors::extension::Extension;
//!
//! #[derive(Clone)]
//! struct CurrentUser { id: u64 }
//!
//! async fn handler(Extension(user): Extension<CurrentUser>) -> String {
//!   format!("user = {}", user.id)
//! }
//! ```

use http::StatusCode;
use tako_rs_core::extractors::Ready;
use tako_rs_core::responder::Responder;

pub struct Extension<T>(pub T);

/// No `T` in the extensions. Holds the full [`std::any::type_name`]; the 500 response names
/// only [`Self::short_name`].
#[derive(Debug)]
pub struct MissingExtension(pub &'static str);

impl MissingExtension {
  /// The type name without its module path; generic arguments keep theirs.
  pub fn short_name(&self) -> &'static str {
    let s: &'static str = self.0;
    let cutoff = s.find('<').unwrap_or(s.len());
    match s[..cutoff].rfind("::") {
      Some(idx) => &s[idx + 2..],
      None => s,
    }
  }
}

impl std::fmt::Display for MissingExtension {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "missing extension: {}", self.short_name())
  }
}

impl std::error::Error for MissingExtension {}

impl Responder for MissingExtension {
  fn into_response(self) -> tako_rs_core::types::Response {
    // The full path would leak crate structure to clients.
    tako_rs_core::responder::FrameworkGenerated::mark(
      (StatusCode::INTERNAL_SERVER_ERROR, self.to_string()).into_response(),
    )
  }
}

tako_rs_core::head_extractor! {
  impl<'a, T> Extension<T> where [T: Clone + Send + Sync + 'static] {
    type Error = MissingExtension;
    const READY: Ready = Ready::Always;
    |head| match head.extensions.get::<T>() {
      Some(value) => Ok(Self(value.clone())),
      None => Err(MissingExtension(std::any::type_name::<T>())),
    }
  }
}
