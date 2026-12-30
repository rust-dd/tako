//! `Validated<T>` checks an extracted `T` with `validator`, or with `garde` when only that is
//! enabled; `Garded<T>` always uses `garde`. A violation responds 422 `application/problem+json`.
//!
//! # Examples
//!
//! ```rust,ignore
//! use serde::Deserialize;
//! use validator::Validate;
//! use tako::extractors::validate::Validated;
//! use tako::extractors::json::Json;
//!
//! #[derive(Deserialize, Validate)]
//! struct CreateUser {
//!     #[validate(email)]
//!     email: String,
//!     #[validate(length(min = 8))]
//!     password: String,
//! }
//!
//! async fn handler(Validated(Json(payload)): Validated<Json<CreateUser>>) {
//!     println!("valid {}", payload.email);
//! }
//! ```

use http::StatusCode;
use http::request::Parts;
use serde::Serialize;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::FromRequestParts;
use tako_rs_core::extractors::Ready;
use tako_rs_core::problem::Problem;
use tako_rs_core::responder::Responder;
use tako_rs_core::router_state::StateType;
use tako_rs_core::types::Request;

pub struct Validated<T>(pub T);

/// Implemented for every `validator::Validate` type, or every `garde::Validate` type when only
/// `garde` is enabled. The extractors implement it when the value inside them does.
pub trait Validate {
  fn validate(&self) -> Result<(), Vec<FieldError>>;
}

/// A rule that a value breaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldError {
  /// Where the value is, such as `address.street` or `items[2].name`. Empty for a rule about
  /// the whole.
  pub field: String,
  /// The name of the rule, such as `length`; `garde` does not tell it.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub code: Option<String>,
  pub message: String,
}

impl std::fmt::Display for FieldError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    if !self.field.is_empty() {
      write!(f, "{}: ", self.field)?;
    }
    f.write_str(&self.message)
  }
}

#[cfg(feature = "validator")]
#[cfg_attr(docsrs, doc(cfg(feature = "validator")))]
impl<T> Validate for T
where
  T: validator::Validate,
{
  fn validate(&self) -> Result<(), Vec<FieldError>> {
    validator::Validate::validate(self).map_err(|errors| {
      let mut found = Vec::new();
      from_validator(&errors, "", &mut found);
      found.sort_by(|a, b| a.field.cmp(&b.field));
      found
    })
  }
}

#[cfg(feature = "validator")]
fn from_validator(errors: &validator::ValidationErrors, parent: &str, found: &mut Vec<FieldError>) {
  use validator::ValidationErrorsKind;

  for (name, kind) in errors.errors() {
    let field = match name.as_ref() {
      // The names that `validator` gives to the whole and to a list without a field.
      "__all__" | "_tmp_validator" => parent.to_owned(),
      name if parent.is_empty() => name.to_owned(),
      name => format!("{parent}.{name}"),
    };
    match kind {
      ValidationErrorsKind::Struct(inner) => from_validator(inner, &field, found),
      ValidationErrorsKind::List(items) => {
        for (index, item) in items {
          from_validator(item, &format!("{field}[{index}]"), found);
        }
      }
      ValidationErrorsKind::Field(errors) => {
        found.extend(errors.iter().map(|error| FieldError {
          field: field.clone(),
          code: Some(error.code.to_string()),
          message: message(error),
        }));
      }
    }
  }
}

#[cfg(feature = "validator")]
fn message(error: &validator::ValidationError) -> String {
  use std::fmt::Write;

  if let Some(message) = &error.message {
    return message.to_string();
  }
  // These two hold what the client sent, which can be a password.
  let sent = |name: &str| matches!(name, "value" | "other");
  let params = error.params.iter().filter(|(name, _)| !sent(name));
  let mut params = params.collect::<Vec<_>>();
  params.sort_by_key(|(name, _)| *name);

  let mut message = format!("does not meet `{}`", error.code);
  for (index, (name, value)) in params.iter().enumerate() {
    let start = if index == 0 { " (" } else { ", " };
    let _ = write!(message, "{start}{name}: {value}");
  }
  if !params.is_empty() {
    message.push(')');
  }
  message
}

#[cfg(feature = "garde")]
fn from_garde(report: &garde::Report) -> Vec<FieldError> {
  let errors = report.iter().map(|(path, error)| FieldError {
    field: path.to_string(),
    code: None,
    message: error.message().to_owned(),
  });
  errors.collect()
}

#[cfg(all(feature = "garde", not(feature = "validator")))]
#[cfg_attr(docsrs, doc(cfg(feature = "garde")))]
impl<T> Validate for T
where
  T: garde::Validate<Context = ()>,
{
  fn validate(&self) -> Result<(), Vec<FieldError>> {
    garde::Validate::validate(self).map_err(|report| from_garde(&report))
  }
}

/// Rejection of [`Validated`] and `Garded`.
#[derive(Debug)]
#[non_exhaustive]
pub enum ValidatedError<E> {
  Inner(E),
  /// Responds 422 with these as the `errors` of the problem.
  Failed(Vec<FieldError>),
}

impl<E: std::fmt::Display> std::fmt::Display for ValidatedError<E> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Inner(error) => error.fmt(f),
      Self::Failed(errors) => write!(f, "validation failed: {}", joined(errors)),
    }
  }
}

fn joined(errors: &[FieldError]) -> String {
  let errors = errors.iter().map(FieldError::to_string);
  errors.collect::<Vec<_>>().join("; ")
}

impl<E: std::error::Error + 'static> std::error::Error for ValidatedError<E> {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::Inner(error) => Some(error),
      Self::Failed(_) => None,
    }
  }
}

impl<E: Responder> Responder for ValidatedError<E> {
  fn into_response(self) -> tako_rs_core::types::Response {
    match self {
      Self::Inner(e) => e.into_response(),
      Self::Failed(errors) => {
        let problem = Problem::from_status(StatusCode::UNPROCESSABLE_ENTITY)
          .with_detail(joined(&errors))
          .with_extension("errors", serde_json::json!(errors));
        tako_rs_core::responder::FrameworkGenerated::mark(problem.into_response())
      }
    }
  }
}

impl<'a, T> FromRequest<'a> for Validated<T>
where
  T: FromRequest<'a> + Validate + Send + 'a,
{
  type Error = ValidatedError<<T as FromRequest<'a>>::Error>;
  const ENTRIES: Entries = <T as FromRequest<'a>>::ENTRIES;
  const STATE: &'static [StateType] = <T as FromRequest<'a>>::STATE;
  const READY: Ready = <T as FromRequest<'a>>::READY;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      let inner = T::from_request(req).await.map_err(ValidatedError::Inner)?;
      Validate::validate(&inner)
        .map_err(ValidatedError::Failed)
        .map(|()| Validated(inner))
    }
  }
}

impl<'a, T> FromRequestParts<'a> for Validated<T>
where
  T: FromRequestParts<'a> + Validate + Send + 'a,
{
  type Error = ValidatedError<<T as FromRequestParts<'a>>::Error>;
  const ENTRIES: Entries = <T as FromRequestParts<'a>>::ENTRIES;
  const STATE: &'static [StateType] = <T as FromRequestParts<'a>>::STATE;
  const READY: Ready = <T as FromRequestParts<'a>>::READY;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      let inner = T::from_request_parts(parts)
        .await
        .map_err(ValidatedError::Inner)?;
      Validate::validate(&inner)
        .map_err(ValidatedError::Failed)
        .map(|()| Validated(inner))
    }
  }
}

/// Checks with `garde` even when `validator` is also enabled.
#[cfg(feature = "garde")]
#[cfg_attr(docsrs, doc(cfg(feature = "garde")))]
pub struct Garded<T>(pub T);

#[cfg(feature = "garde")]
impl<'a, T> FromRequest<'a> for Garded<T>
where
  T: FromRequest<'a> + garde::Validate<Context = ()> + Send + 'a,
{
  type Error = ValidatedError<<T as FromRequest<'a>>::Error>;
  const ENTRIES: Entries = <T as FromRequest<'a>>::ENTRIES;
  const STATE: &'static [StateType] = <T as FromRequest<'a>>::STATE;
  const READY: Ready = <T as FromRequest<'a>>::READY;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      let inner = T::from_request(req).await.map_err(ValidatedError::Inner)?;
      garde::Validate::validate(&inner)
        .map_err(|report| ValidatedError::Failed(from_garde(&report)))
        .map(|()| Garded(inner))
    }
  }
}

#[cfg(feature = "garde")]
impl<'a, T> FromRequestParts<'a> for Garded<T>
where
  T: FromRequestParts<'a> + garde::Validate<Context = ()> + Send + 'a,
{
  type Error = ValidatedError<<T as FromRequestParts<'a>>::Error>;
  const ENTRIES: Entries = <T as FromRequestParts<'a>>::ENTRIES;
  const STATE: &'static [StateType] = <T as FromRequestParts<'a>>::STATE;
  const READY: Ready = <T as FromRequestParts<'a>>::READY;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      let inner = T::from_request_parts(parts)
        .await
        .map_err(ValidatedError::Inner)?;
      garde::Validate::validate(&inner)
        .map_err(|report| ValidatedError::Failed(from_garde(&report)))
        .map(|()| Garded(inner))
    }
  }
}
