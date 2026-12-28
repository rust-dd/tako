//! The `Params<T>` extractor and the `PathParams` request-extension carrier.

use serde::de::DeserializeOwned;
use smallvec::SmallVec;

use super::deserializer::PathParamsDeserializer;
use super::error::ParamsError;
use crate::extractors::Entries;
use crate::extractors::FromRequest;
use crate::extractors::FromRequestParts;
use crate::extractors::Ready;
use crate::types::Request;

/// The matched parameters as `(name, value)` pairs, in path order and percent-decoded.
#[derive(Clone, Default)]
#[doc(hidden)]
pub struct PathParams(pub SmallVec<[(std::sync::Arc<str>, String); 4]>);

/// Takes the place of [`PathParams`] when the named value does not decode to UTF-8.
#[derive(Clone)]
pub(crate) struct InvalidPathParam(pub(crate) std::sync::Arc<str>);

/// Deserializes the matched path parameters into `T`: a struct, a tuple or a single value.
#[doc(alias = "params")]
pub struct Params<T>(pub T);

crate::validate_inner!(Params<T>, 0);

impl<'a, T> FromRequest<'a> for Params<T>
where
  T: DeserializeOwned + Send + 'a,
{
  type Error = ParamsError;
  const ENTRIES: Entries = Entries::PARAMS;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Self::extract_params(req.extensions()))
  }
}

impl<'a, T> FromRequestParts<'a> for Params<T>
where
  T: DeserializeOwned + Send + 'a,
{
  type Error = ParamsError;
  const ENTRIES: Entries = Entries::PARAMS;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut http::request::Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Self::extract_params(&parts.extensions))
  }
}

impl<T> Params<T>
where
  T: DeserializeOwned,
{
  fn extract_params(extensions: &http::Extensions) -> Result<Params<T>, ParamsError> {
    let Some(path_params) = extensions.get::<PathParams>() else {
      if let Some(InvalidPathParam(name)) = extensions.get::<InvalidPathParam>() {
        let error = format!("`{name}` is not valid UTF-8");
        return Err(ParamsError::DeserializationError(error));
      }
      // A route without parameters suits only a `T` that needs none, such as an `Option`.
      return T::deserialize(PathParamsDeserializer(&[]))
        .map(Params)
        .map_err(|_| ParamsError::MissingPathParams);
    };

    let parsed = T::deserialize(PathParamsDeserializer(&path_params.0))
      .map_err(|e| ParamsError::DeserializationError(e.to_string()))?;

    Ok(Params(parsed))
  }
}

#[cfg(test)]
mod tests {
  use serde::Deserialize;

  use super::*;

  #[derive(Debug, Deserialize, PartialEq)]
  struct UserParams {
    id: u64,
    name: String,
  }

  #[test]
  fn extract_params_returns_missing_when_extension_absent() {
    let extensions = http::Extensions::new();
    match Params::<UserParams>::extract_params(&extensions) {
      Err(e) => assert_eq!(e, ParamsError::MissingPathParams),
      Ok(_) => panic!("expected MissingPathParams"),
    }
  }

  #[test]
  fn extract_params_returns_value_when_extension_present() {
    let mut extensions = http::Extensions::new();
    let mut params = SmallVec::<[(std::sync::Arc<str>, String); 4]>::new();
    params.push(("id".into(), "5".to_string()));
    params.push(("name".into(), "bob".to_string()));
    extensions.insert(PathParams(params));

    let extracted = Params::<UserParams>::extract_params(&extensions).expect("extract ok");
    assert_eq!(
      extracted.0,
      UserParams {
        id: 5,
        name: "bob".to_string(),
      }
    );
  }
}
