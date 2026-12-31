//! The `Params<T>` extractor and the `PathParams` request-extension carrier.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use smallvec::SmallVec;

use super::deserializer::PathParamsDeserializer;
use super::error::ParamsError;
use crate::extractors::Entries;
use crate::extractors::Ready;

/// The matched parameters as `(name, value)` pairs, in path order and percent-decoded.
#[derive(Clone, Default)]
pub struct PathParams(pub(crate) SmallVec<[(Arc<str>, String); 4]>);

impl PathParams {
  /// The value of the parameter `name`.
  #[inline]
  #[must_use]
  pub fn get(&self, name: &str) -> Option<&str> {
    self.iter().find(|(key, _)| *key == name).map(|(_, v)| v)
  }

  #[inline]
  pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
    self.0.iter().map(|(key, value)| (&**key, &**value))
  }
}

impl<K: Into<Arc<str>>, V: Into<String>> FromIterator<(K, V)> for PathParams {
  fn from_iter<I: IntoIterator<Item = (K, V)>>(pairs: I) -> Self {
    let pairs = pairs.into_iter();
    Self(pairs.map(|(k, v)| (k.into(), v.into())).collect())
  }
}

/// Takes the place of [`PathParams`] when the named value does not decode to UTF-8.
#[derive(Clone)]
pub(crate) struct InvalidPathParam(pub(crate) Arc<str>);

/// Deserializes the matched path parameters into `T`: a struct, a tuple or a single value.
#[doc(alias = "params")]
pub struct Params<T>(pub T);

crate::validate_inner!(Params<T>, 0);

crate::head_extractor! {
  impl<'a, T> Params<T> where [T: DeserializeOwned + Send + 'a] {
    type Error = ParamsError;
    const ENTRIES: Entries = Entries::PARAMS;
    const READY: Ready = Ready::Always;
    |head| Self::extract_params(head.extensions)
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
    extensions.insert(PathParams::from_iter([("id", "5"), ("name", "bob")]));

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
