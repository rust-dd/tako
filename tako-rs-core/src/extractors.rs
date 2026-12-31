//! [`FromRequest`] and [`FromRequestParts`], plus the extractors whose types the router uses.
//!
//! # Examples
//!
//! ```rust
//! use tako::extractors::{FromRequest, FromRequestParts};
//! use tako::types::Request;
//! use http::request::Parts;
//! use anyhow::Result;
//!
//! // Simple header extractor
//! struct UserAgent(String);
//!
//! impl<'a> FromRequestParts<'a> for UserAgent {
//!     type Error = &'static str;
//!
//!     async fn from_request_parts(parts: &'a mut Parts) -> Result<Self, Self::Error> {
//!         let user_agent = parts.headers
//!             .get("user-agent")
//!             .and_then(|v| v.to_str().ok())
//!             .unwrap_or("unknown");
//!         Ok(UserAgent(user_agent.to_string()))
//!     }
//! }
//! ```

use http::request::Parts;

use crate::router_state::StateType;

/// Lets the validation crates look through an extractor at the value it holds.
#[doc(hidden)]
#[macro_export]
macro_rules! validate_inner {
  ($extractor:ident<$value:ident $(, $other:ident)*>, $field:tt) => {
    #[cfg(feature = "validator")]
    impl<$value: validator::Validate $(, $other)*> validator::Validate
      for $extractor<$value $(, $other)*>
    {
      fn validate(&self) -> Result<(), validator::ValidationErrors> {
        self.$field.validate()
      }
    }

    #[cfg(feature = "garde")]
    impl<$value: garde::Validate $(, $other)*> garde::Validate for $extractor<$value $(, $other)*> {
      type Context = $value::Context;

      fn validate_into(
        &self,
        context: &Self::Context,
        parent: &mut dyn FnMut() -> garde::Path,
        report: &mut garde::Report,
      ) {
        self.$field.validate_into(context, parent, report);
      }
    }
  };
}

/// What [`head_extractor`](crate::head_extractor) extracts from.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct Head<'a> {
  pub headers: &'a http::HeaderMap,
  pub uri: &'a http::Uri,
  pub extensions: &'a http::Extensions,
}

/// Writes [`FromRequest`] and [`FromRequestParts`] for an extractor that only reads the [`Head`]
/// and never waits. Each impl gets the constants as they are written.
#[doc(hidden)]
#[macro_export]
macro_rules! head_extractor {
  (
    impl<$life:lifetime $(, $param:ident)*> $extractor:ty $(where [$($bounds:tt)*])? {
      type Error = $error:ty;
      $(const $name:ident: $kind:ty = $value:expr;)*
      |$head:ident| $extract:expr
    }
  ) => {
    impl<$life $(, $param)*> $crate::extractors::FromRequest<$life> for $extractor
    $(where $($bounds)*)?
    {
      type Error = $error;
      $(const $name: $kind = $value;)*

      fn from_request(
        req: &$life mut $crate::types::Request,
      ) -> impl ::core::future::Future<Output = ::core::result::Result<Self, Self::Error>>
      + Send
      + $life {
        let req = &*req;
        let $head = $crate::extractors::Head {
          headers: req.headers(),
          uri: req.uri(),
          extensions: req.extensions(),
        };
        ::core::future::ready($extract)
      }
    }

    impl<$life $(, $param)*> $crate::extractors::FromRequestParts<$life> for $extractor
    $(where $($bounds)*)?
    {
      type Error = $error;
      $(const $name: $kind = $value;)*

      fn from_request_parts(
        parts: &$life mut ::http::request::Parts,
      ) -> impl ::core::future::Future<Output = ::core::result::Result<Self, Self::Error>>
      + Send
      + $life {
        let parts = &*parts;
        let $head = $crate::extractors::Head {
          headers: &parts.headers,
          uri: &parts.uri,
          extensions: &parts.extensions,
        };
        ::core::future::ready($extract)
      }
    }
  };
}

/// Whether `Content-Type` is `application/json` or an `application/*+json` type.
#[doc(hidden)]
pub fn is_json_content_type(headers: &http::HeaderMap) -> bool {
  let Some(value) = headers.get(http::header::CONTENT_TYPE) else {
    return false;
  };
  // The common exact value skips the MIME parse, which allocates a lowercased copy.
  if value.as_bytes().eq_ignore_ascii_case(b"application/json") {
    return true;
  }
  value
    .to_str()
    .ok()
    .and_then(|ct| ct.parse::<mime_guess::Mime>().ok())
    .is_some_and(|mime| {
      mime.type_() == "application"
        && (mime.subtype() == "json" || mime.suffix().is_some_and(|s| s == "json"))
    })
}

pub mod body;
pub mod json;
pub mod params;
pub mod range;
pub mod typed_params;

/// When an extractor's future completes on its first poll. A handler whose extractors all do
/// for the request at hand extracts at once and keeps no request in its future.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ready {
  /// It may wait, so the handler awaits it.
  Never,
  Always,
  /// Once the whole request body has arrived, as for a body extractor.
  IfBuffered,
}

impl Ready {
  pub(crate) const fn now(self, buffered: bool) -> bool {
    match self {
      Self::Never => false,
      Self::Always => true,
      Self::IfBuffered => buffered,
    }
  }
}

/// Request extensions the router provides; a route whose middleware, if any, are all hooks
/// attaches only those that its handler's extractors list in `ENTRIES`, any other route all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Entries(u8);

impl Entries {
  pub const NONE: Self = Self(0);
  /// [`ConnInfo`](crate::conn_info::ConnInfo) and the peer `SocketAddr`.
  pub const CONN: Self = Self(1);
  /// [`MatchedPath`](crate::router_state::MatchedPath).
  pub const MATCHED_PATH: Self = Self(1 << 1);
  /// The matched path parameters.
  pub const PARAMS: Self = Self(1 << 2);
  /// The router or route state that `State<T>` reads.
  pub const STATE: Self = Self(1 << 3);
  /// The limit, budget and pace that body extractors enforce.
  pub const BODY_LIMIT: Self = Self(1 << 4);
  /// The route's SIMD JSON mode.
  pub const SIMD_JSON: Self = Self(1 << 5);
  /// Every entry; the default for extractors that list none.
  pub const ALL: Self = Self(0b11_1111);

  /// The entries in either set.
  #[must_use]
  pub const fn union(self, other: Self) -> Self {
    Self(self.0 | other.0)
  }

  /// Whether every entry in `other` is also in `self`.
  #[must_use]
  pub const fn contains(self, other: Self) -> bool {
    self.0 & other.0 == other.0
  }
}

/// Extracts a value from the whole request, body included; a handler's last argument is one.
///
/// # Examples
///
/// ```rust
/// use tako::extractors::FromRequest;
/// use tako::types::Request;
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct CreateUser {
///     name: String,
///     email: String,
/// }
///
/// // Custom JSON extractor implementation
/// impl<'a> FromRequest<'a> for CreateUser {
///     type Error = &'static str;
///
///     async fn from_request(req: &'a mut Request) -> Result<Self, Self::Error> {
///         // In a real implementation, this would parse JSON from the request body
///         Ok(CreateUser {
///             name: "John Doe".to_string(),
///             email: "john@example.com".to_string(),
///         })
///     }
/// }
/// ```
#[diagnostic::on_unimplemented(
  message = "`{Self}` is not an extractor",
  label = "not an extractor",
  note = "the last argument of a handler implements `FromRequest`",
  note = "a type with `FromRequestParts` also needs `impl FromRequestViaParts` to be the last one",
  note = "a value of the path, such as an id, comes from `Path`"
)]
pub trait FromRequest<'a>: Sized {
  /// Sent as the response, instead of calling the handler, when extraction fails.
  type Error: crate::responder::Responder;

  /// Entries this extractor reads; the default, [`Entries::ALL`], is always correct, while
  /// an entry left out is missing on routes without middleware or with hooks only.
  const ENTRIES: Entries = Entries::ALL;

  /// State this extractor fails without. A server does not start while a route lacks a type
  /// listed here; one that is not listed is missed by the first request.
  const STATE: &'static [StateType] = &[];

  /// When the future of `from_request` completes on its first poll; an extractor that claims it
  /// and then waits answers 500.
  const READY: Ready = Ready::Never;

  fn from_request(
    req: &'a mut crate::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a;
}

/// Extracts a value from the request head; every handler argument but the last is one.
///
/// # Examples
///
/// ```rust
/// use tako::extractors::FromRequestParts;
/// use http::request::Parts;
/// use http::Method;
///
/// struct RequestMethod(Method);
///
/// impl<'a> FromRequestParts<'a> for RequestMethod {
///     type Error = &'static str;
///
///     async fn from_request_parts(parts: &'a mut Parts) -> Result<Self, Self::Error> {
///         Ok(RequestMethod(parts.method.clone()))
///     }
/// }
///
/// // Usage in a handler
/// async fn handler(method: RequestMethod) -> String {
///     format!("Request method: {}", method.0)
/// }
/// ```
#[diagnostic::on_unimplemented(
  message = "`{Self}` does not extract from the head of a request",
  label = "not a `FromRequestParts` extractor",
  note = "every argument of a handler but the last implements `FromRequestParts`",
  note = "an extractor that reads the body, such as `Json`, must be the last argument",
  note = "a value of the path, such as an id, comes from `Path`"
)]
pub trait FromRequestParts<'a>: Sized {
  /// Sent as the response, instead of calling the handler, when extraction fails.
  type Error: crate::responder::Responder;

  /// Entries this extractor reads; the default, [`Entries::ALL`], is always correct, while
  /// an entry left out is missing on routes without middleware or with hooks only.
  const ENTRIES: Entries = Entries::ALL;

  /// State this extractor fails without. A server does not start while a route lacks a type
  /// listed here; one that is not listed is missed by the first request.
  const STATE: &'static [StateType] = &[];

  /// When the future of `from_request_parts` completes on its first poll, as for
  /// [`FromRequest::READY`].
  const READY: Ready = Ready::Never;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a;
}

/// Makes `Option<Self>` an extractor, which is `None` when the request does not carry the value.
///
/// ```rust
/// use http::request::Parts;
/// use tako::extractors::OptionalFromRequestParts;
///
/// struct Coupon(String);
///
/// impl<'a> OptionalFromRequestParts<'a> for Coupon {
///     type Error = http::StatusCode;
///
///     async fn from_request_parts(parts: &'a mut Parts) -> Result<Option<Self>, Self::Error> {
///         let Some(value) = parts.headers.get("x-coupon") else {
///             return Ok(None);
///         };
///         let code = value.to_str().map_err(|_| http::StatusCode::BAD_REQUEST)?;
///         Ok(Some(Coupon(code.to_owned())))
///     }
/// }
///
/// async fn price(coupon: Option<Coupon>) -> &'static str {
///     if coupon.is_some() { "90" } else { "100" }
/// }
///
/// tako::router::Router::new().get("/price", price);
/// ```
#[diagnostic::on_unimplemented(
  message = "`Option<{Self}>` is not an extractor",
  label = "`{Self}` has no optional form",
  note = "a handler takes `Option<{Self}>` once `{Self}` implements `OptionalFromRequestParts`"
)]
pub trait OptionalFromRequestParts<'a>: Sized {
  /// Sent as the response, instead of calling the handler, when extraction fails.
  type Error: crate::responder::Responder;

  /// As [`FromRequestParts::ENTRIES`].
  const ENTRIES: Entries = Entries::ALL;

  /// As [`FromRequestParts::STATE`].
  const STATE: &'static [StateType] = &[];

  /// As [`FromRequestParts::READY`].
  const READY: Ready = Ready::Never;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Option<Self>, Self::Error>> + Send + 'a;
}

impl<'a, T: OptionalFromRequestParts<'a>> FromRequestParts<'a> for Option<T> {
  type Error = T::Error;
  const ENTRIES: Entries = T::ENTRIES;
  const STATE: &'static [StateType] = T::STATE;
  const READY: Ready = T::READY;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    T::from_request_parts(parts)
  }
}

impl<T> FromRequestViaParts for Option<T> {}

/// Opts a [`FromRequestParts`] extractor into [`FromRequest`], so it can also be a handler's
/// last argument.
///
/// ```rust
/// use http::request::Parts;
/// use tako::extractors::{FromRequestParts, FromRequestViaParts};
///
/// struct Admin;
///
/// impl<'a> FromRequestParts<'a> for Admin {
///     type Error = http::StatusCode;
///
///     async fn from_request_parts(parts: &'a mut Parts) -> Result<Self, Self::Error> {
///         parts.headers.contains_key("x-admin").then_some(Admin).ok_or(http::StatusCode::FORBIDDEN)
///     }
/// }
///
/// impl FromRequestViaParts for Admin {}
///
/// async fn me(_admin: Admin) -> &'static str {
///     "admin"
/// }
///
/// tako::router::Router::new().get("/me", me);
/// ```
pub trait FromRequestViaParts {}

impl<'a, T, E> FromRequest<'a> for T
where
  T: for<'p> FromRequestParts<'p, Error = E> + FromRequestViaParts + Send + 'a,
  E: crate::responder::Responder + Send + 'a,
{
  type Error = E;
  const ENTRIES: Entries = <T as FromRequestParts<'static>>::ENTRIES;
  const STATE: &'static [StateType] = <T as FromRequestParts<'static>>::STATE;
  const READY: Ready = <T as FromRequestParts<'static>>::READY;

  fn from_request(
    req: &'a mut crate::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      let (mut parts, body) = std::mem::take(req).into_parts();
      let result = T::from_request_parts(&mut parts).await;
      *req = crate::types::Request::from_parts(parts, body);
      result
    }
  }
}
