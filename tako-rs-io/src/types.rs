//! Requests and responses with [`TakoBody`] as their body.

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;

use crate::body::TakoBody;

/// A request and its body.
pub type Request = http::Request<TakoBody>;

/// A response and its body.
pub type Response = http::Response<TakoBody>;

/// The boxed form of `TakoBody`: `Send` but not `Sync`, so stream sources need not be `Sync`.
#[doc(hidden)]
pub type BoxBody = UnsyncBoxBody<Bytes, BoxError>;

/// The error type of `TakoBody` frames.
#[doc(hidden)]
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
