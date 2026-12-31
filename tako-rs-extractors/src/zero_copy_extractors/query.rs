//! The query string, raw or deserialized into a `T` that borrows from the URI.

use std::convert::Infallible;
use std::future::ready;

use http::request::Parts;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::FromRequestParts;

use crate::query;
use crate::query::QueryError;

/// The raw query string; empty when there is none.
pub struct RawQueryBorrowed<'a>(pub &'a str);

impl<'a> FromRequest<'a> for RawQueryBorrowed<'a> {
  type Error = Infallible;

  fn from_request(
    req: &'a mut tako_rs_core::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    ready(Ok(RawQueryBorrowed(req.uri().query().unwrap_or(""))))
  }
}

impl<'a> FromRequestParts<'a> for RawQueryBorrowed<'a> {
  type Error = Infallible;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    ready(Ok(RawQueryBorrowed(parts.uri.query().unwrap_or(""))))
  }
}

/// The query string as a `T` that may borrow from the URI.
pub struct QueryBorrowed<'a, T>(pub T, std::marker::PhantomData<&'a ()>);

impl<'a, T> FromRequest<'a> for QueryBorrowed<'a, T>
where
  T: serde::Deserialize<'a> + Send + 'a,
{
  type Error = QueryError;

  fn from_request(
    req: &'a mut tako_rs_core::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    let value = query::parse::<T>(req.uri().query());
    ready(value.map(|value| QueryBorrowed(value, std::marker::PhantomData)))
  }
}

impl<'a, T> FromRequestParts<'a> for QueryBorrowed<'a, T>
where
  T: serde::Deserialize<'a> + Send + 'a,
{
  type Error = QueryError;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    let value = query::parse::<T>(parts.uri.query());
    ready(value.map(|value| QueryBorrowed(value, std::marker::PhantomData)))
  }
}
