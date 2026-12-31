//! The query string, raw or deserialized into a `T` that borrows from the URI.

use std::convert::Infallible;

use crate::query;
use crate::query::QueryError;

/// The raw query string; empty when there is none.
pub struct RawQueryBorrowed<'a>(pub &'a str);

tako_rs_core::head_extractor! {
  impl<'a> RawQueryBorrowed<'a> {
    type Error = Infallible;
    |head| Ok(Self(head.uri.query().unwrap_or("")))
  }
}

/// The query string as a `T` that may borrow from the URI.
pub struct QueryBorrowed<'a, T>(pub T, std::marker::PhantomData<&'a ()>);

tako_rs_core::head_extractor! {
  impl<'a, T> QueryBorrowed<'a, T> where [T: serde::Deserialize<'a> + Send + 'a] {
    type Error = QueryError;
    |head| {
      let value = query::parse::<T>(head.uri.query());
      value.map(|value| Self(value, std::marker::PhantomData))
    }
  }
}
