#![allow(non_snake_case)]

//! The [`Handler`] trait, implemented for async functions of up to 12 extractors.
//!
//! # Examples
//!
//! ```rust
//! use tako::router::Router;
//! use tako::types::{Request, Response};
//! use tako::body::TakoBody;
//! use std::future::Future;
//!
//! // Simple handler function
//! async fn hello_handler(_req: Request) -> &'static str {
//!     "Hello, World!"
//! }
//!
//! // Handler with custom response type
//! async fn json_handler(_req: Request) -> Response {
//!     Response::new(TakoBody::from(r#"{"message": "Hello, JSON!"}"#))
//! }
//!
//! let mut router = Router::new();
//! router.get("/", hello_handler);
//! ```

mod future;
mod lend;
#[cfg(local_router)]
mod local;

use std::future::Future;
use std::sync::Arc;

use futures_util::FutureExt;
use http::StatusCode;

pub(crate) use self::future::HandlerFuture;
pub(crate) use self::lend::Free;
pub(crate) use self::lend::Held;
pub(crate) use self::lend::Lender;
pub(crate) use self::lend::Loan;
pub use self::lend::SendCall;
pub(crate) use self::lend::Sendable;
pub(crate) use self::lend::is_free;
use crate::extractors::Entries;
use crate::extractors::FromRequest;
use crate::extractors::FromRequestParts;
use crate::extractors::Ready;
use crate::responder::FrameworkGenerated;
use crate::responder::Responder;
use crate::router::MaybeSend;
use crate::router::Mode;
use crate::router::Responding;
use crate::router::Shared;
use crate::router_state::StateType;
use crate::types::Request;
use crate::types::Response;

/// Implemented for async functions and closures whose arguments are all extractors.
///
/// # Examples
///
/// ```rust
/// use tako_rs_core::handler::Handler;
/// use tako::types::{Request, Response};
/// use tako::responder::Responder;
/// use http::StatusCode;
///
/// // Simple string handler
/// async fn text_handler(_req: Request) -> &'static str {
///     "Hello, World!"
/// }
///
/// // Status code with body
/// async fn status_handler(_req: Request) -> (StatusCode, &'static str) {
///     (StatusCode::CREATED, "Resource created")
/// }
///
/// // Custom response handler
/// async fn custom_handler(_req: Request) -> Response {
///     Response::new(tako::body::TakoBody::from("Custom response"))
/// }
/// ```
/// Body extractors must be last; all preceding arguments implement `FromRequestParts`.
///
/// ```compile_fail
/// use tako_rs_core::{router::Router, extractors::json::Json};
/// async fn two_bodies(_: Json<String>, _: Json<String>) {}
/// Router::new().post("/", two_bodies);
/// ```
#[diagnostic::on_unimplemented(
  message = "`{Self}` is not a handler",
  label = "not a handler",
  note = "a handler is an `async fn`, or a closure that returns a future, with at most 12 arguments",
  note = "a closure that uses a variable from outside is an `async move |..|` closure",
  note = "its arguments are extractors, and only the last one may read the body, as `Json` does",
  note = "its result implements `Responder`, and so does the error of a `Result`",
  note = "its future is `Send`, except on a local router",
  note = "`#[tako::handler]` on the function shows which of these is wrong"
)]
pub trait Handler<T>: Send + Sync + 'static {
  /// Framework entries the handler's extractors read.
  const ENTRIES: Entries = Entries::ALL;

  /// The state each of its extractors fails without.
  #[doc(hidden)]
  const STATE: &'static [&'static [StateType]] = &[];

  /// Answers one request; only a local router takes a future that is not `Send`.
  fn call(&self, req: Request) -> impl Future<Output = Response> + MaybeSend;

  /// The future `call` returns, erased, with the loan of the handler that it borrows.
  #[doc(hidden)]
  fn start<L: Loan<Closure = Self>>(
    loan: L,
    req: Request,
    _: private::Token,
  ) -> HandlerFuture<impl MaybeSend>
  where
    Self: Sized,
    T: 'static,
  {
    // SAFETY: `call` can keep what it borrows for a caller's lifetime only in its future.
    HandlerFuture::of(unsafe { Held::start(loan, |handler: &'static Self| handler.call(req)) })
  }
}

mod private {
  /// Keeps `Handler::start` out of other crates' reach.
  pub struct Token(pub(super) ());
}

/// A handler a router of mode `M` can run; a shared router's must have a `Send` future.
#[diagnostic::on_unimplemented(
  message = "`{Self}` is not a handler",
  label = "not a handler",
  note = "a handler is an `async fn`, or a closure that returns a future, with at most 12 arguments",
  note = "a closure that uses a variable from outside is an `async move |..|` closure",
  note = "its arguments are extractors, and only the last one may read the body, as `Json` does",
  note = "its result implements `Responder`, and so does the error of a `Result`",
  note = "its future is `Send`, except on a local router",
  note = "`#[tako::handler]` on the function shows which of these is wrong"
)]
pub trait RouteHandler<T, M: Mode>: Handler<T> {
  #[doc(hidden)]
  fn answer<L: Loan<Closure = Self>>(loan: L, req: Request) -> HandlerFuture<M::Kind>;
}

#[cfg(not(local_router))]
impl<H: Handler<T>, T: 'static> RouteHandler<T, Shared> for H {
  fn answer<L: Loan<Closure = Self>>(loan: L, req: Request) -> HandlerFuture {
    H::start(loan, req, private::Token(())).retag()
  }
}

type Erased<K> = Arc<dyn Fn(Request) -> HandlerFuture<K> + Send + Sync>;

/// A type-erased [`Handler`], cheap to clone.
pub struct BoxHandler<M: Mode = Shared> {
  inner: Erased<M::Kind>,
  entries: Entries,
  state: &'static [&'static [StateType]],
}

impl<M: Mode> Clone for BoxHandler<M> {
  fn clone(&self) -> Self {
    Self {
      inner: Arc::clone(&self.inner),
      entries: self.entries,
      state: self.state,
    }
  }
}

impl BoxHandler {
  #[cfg(test)]
  pub(crate) fn new<H, T>(h: H) -> Self
  where
    H: RouteHandler<T, Shared>,
  {
    Self::from_handler::<H, T>(h)
  }
}

impl<M: Mode> BoxHandler<M> {
  pub(crate) fn from_handler<H, T>(h: H) -> Self
  where
    H: RouteHandler<T, M>,
  {
    let inner: Erased<M::Kind> = if const { is_free::<H>() } {
      let loan = Free::new(h);
      Arc::new(move |req| H::answer(loan, req))
    } else {
      let lender = Lender::new(h);
      Arc::new(move |req| H::answer(lender.lease(), req))
    };
    Self {
      inner,
      entries: H::ENTRIES,
      state: H::STATE,
    }
  }

  /// The router's own answer to one request, which may read every entry.
  pub(crate) fn answering(
    answer: impl Fn(Request) -> HandlerFuture<M::Kind> + Send + Sync + 'static,
  ) -> Self {
    Self {
      inner: Arc::new(answer),
      entries: Entries::ALL,
      state: &[],
    }
  }

  /// Framework entries the handler's extractors read.
  pub(crate) fn entries(&self) -> Entries {
    self.entries
  }

  /// State the handler's extractors fail without.
  pub(crate) fn state(&self) -> impl Iterator<Item = StateType> {
    self.state.iter().flat_map(|types| types.iter().copied())
  }

  pub(crate) fn call(&self, req: Request) -> HandlerFuture<M::Kind> {
    (self.inner)(req)
  }
}

trait Extract: Sized + MaybeSend {
  type Error: Responder;
  const ENTRIES: Entries;
  const STATE: &'static [StateType];
  const READY: Ready;
  fn extract(req: &mut Request) -> impl Future<Output = Result<Self, Self::Error>> + Send;
}

impl<T, E> Extract for T
where
  T: MaybeSend,
  E: Responder,
  for<'a> T: FromRequest<'a, Error = E>,
{
  type Error = E;
  const ENTRIES: Entries = <T as FromRequest<'static>>::ENTRIES;
  const STATE: &'static [StateType] = <T as FromRequest<'static>>::STATE;
  const READY: Ready = <T as FromRequest<'static>>::READY;
  fn extract(req: &mut Request) -> impl Future<Output = Result<Self, E>> + Send {
    T::from_request(req)
  }
}

trait ExtractParts: Sized + MaybeSend {
  type Error: Responder;
  const ENTRIES: Entries;
  const STATE: &'static [StateType];
  const READY: Ready;
  fn extract(
    parts: &mut http::request::Parts,
  ) -> impl Future<Output = Result<Self, Self::Error>> + Send;
}

impl<T, E> ExtractParts for T
where
  T: MaybeSend,
  E: Responder,
  for<'a> T: FromRequestParts<'a, Error = E>,
{
  type Error = E;
  const ENTRIES: Entries = <T as FromRequestParts<'static>>::ENTRIES;
  const STATE: &'static [StateType] = <T as FromRequestParts<'static>>::STATE;
  const READY: Ready = <T as FromRequestParts<'static>>::READY;
  fn extract(parts: &mut http::request::Parts) -> impl Future<Output = Result<Self, E>> + Send {
    T::from_request_parts(parts)
  }
}

/// The value of an extractor ready for this request, or the response instead.
fn now<T, E: Responder, K>(
  extract: impl Future<Output = Result<T, E>>,
) -> Result<T, HandlerFuture<K>> {
  let response = match extract.now_or_never() {
    Some(Ok(value)) => return Ok(value),
    Some(Err(error)) => error.into_response(),
    None => {
      tracing::error!("an extractor claimed to be ready but its future is pending");
      FrameworkGenerated::mark(StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
  };
  Err(HandlerFuture::sendable(std::future::ready(response)))
}

/// A closure whose future may run: a `Send` one, unless a router may be local, for which
/// [`RouteHandler`] looks at the future itself.
#[doc(hidden)]
#[cfg(not(local_router))]
pub trait Callable<Args>: SendCall<Args> {}
#[cfg(not(local_router))]
impl<F: SendCall<Args>, Args> Callable<Args> for F {}

#[doc(hidden)]
#[cfg(local_router)]
pub trait Callable<Args> {}
#[cfg(local_router)]
impl<F, Args> Callable<Args> for F {}

/// The future of a [`Callable`].
#[cfg(not(local_router))]
fn called<Fut>(future: Fut) -> Sendable<Fut> {
  // SAFETY: only the impls below call this, for closures with `SendCall`.
  unsafe { Sendable::new(future) }
}

#[cfg(local_router)]
fn called<Fut>(future: Fut) -> Fut {
  future
}

impl<F, R> Handler<()> for F
where
  F: AsyncFn() -> R + Callable<()> + Send + Sync + 'static,
  R: Responder + 'static,
{
  const ENTRIES: Entries = Entries::NONE;

  fn call(&self, req: Request) -> impl Future<Output = Response> + MaybeSend {
    crate::recycle::recycle_parts(req.into_parts().0);
    Responding {
      future: called(self()),
    }
  }
}

macro_rules! impl_handler {
  ($($Part:ident,)* ; $Last:ident) => {
    impl<F, R, $($Part,)* $Last> Handler<($($Part,)* $Last,)> for F
    where
      F: AsyncFn($($Part,)* $Last) -> R + Callable<($($Part,)* $Last,)> + Send + Sync + 'static,
      R: Responder + 'static,
      $($Part: ExtractParts + 'static,)*
      $Last: Extract + 'static,
    {
      const ENTRIES: Entries = Entries::NONE
        $(.union(<$Part as ExtractParts>::ENTRIES))*
        .union(<$Last as Extract>::ENTRIES);
      const STATE: &'static [&'static [StateType]] =
        &[$(<$Part as ExtractParts>::STATE,)* <$Last as Extract>::STATE];

      async fn call(&self, req: Request) -> Response {
        #[allow(unused_mut)]
        let (mut parts, body) = req.into_parts();
        $(let $Part = match <$Part as ExtractParts>::extract(&mut parts).await {
          Ok(value) => value,
          Err(error) => return error.into_response(),
        };)*
        let mut req = Request::from_parts(parts, body);
        let last = match <$Last as Extract>::extract(&mut req).await {
          Ok(value) => value,
          Err(error) => return error.into_response(),
        };
        crate::recycle::recycle_headers(std::mem::take(req.headers_mut()));
        crate::recycle::recycle_extensions(std::mem::take(req.extensions_mut()));
        called(self($($Part,)* last)).await.into_response()
      }

      fn start<L: Loan<Closure = Self>>(
        loan: L,
        req: Request,
        _: private::Token,
      ) -> HandlerFuture<impl MaybeSend> {
        let buffered = req.body().is_buffered();
        let ready = $(<$Part as ExtractParts>::READY.now(buffered) &&)*
          <$Last as Extract>::READY.now(buffered);
        if !ready {
          // SAFETY: `call` borrows the closure in its future only.
          let slow = unsafe { Held::start(loan, |handler: &'static Self| handler.call(req)) };
          return HandlerFuture::second(slow);
        }
        #[allow(unused_mut)]
        let (mut parts, body) = req.into_parts();
        $(let $Part = match now(<$Part as ExtractParts>::extract(&mut parts)) {
          Ok(value) => value,
          Err(response) => return response,
        };)*
        let mut req = Request::from_parts(parts, body);
        let last = match now(<$Last as Extract>::extract(&mut req)) {
          Ok(value) => value,
          Err(response) => return response,
        };
        crate::recycle::recycle_parts(req.into_parts().0);
        let call = |handler: &'static Self| Responding {
          future: called(handler($($Part,)* last)),
        };
        // SAFETY: a closure can keep its borrowed captures only in its future.
        HandlerFuture::first(unsafe { Held::start(loan, call) })
      }
    }
  };
}

impl_handler!(; T1);
impl_handler!(T1, ; T2);
impl_handler!(T1, T2, ; T3);
impl_handler!(T1, T2, T3, ; T4);
impl_handler!(T1, T2, T3, T4, ; T5);
impl_handler!(T1, T2, T3, T4, T5, ; T6);
impl_handler!(T1, T2, T3, T4, T5, T6, ; T7);
impl_handler!(T1, T2, T3, T4, T5, T6, T7, ; T8);
impl_handler!(T1, T2, T3, T4, T5, T6, T7, T8, ; T9);
impl_handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, ; T10);
impl_handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, ; T11);
impl_handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, ; T12);

#[cfg(test)]
mod tests {
  use std::collections::HashMap;
  use std::convert::Infallible;
  use std::future::Future;

  use http::HeaderMap;
  use http::HeaderValue;
  use http::header::HOST;

  use super::BoxHandler;
  use crate::body::TakoBody;
  use crate::extractors::Entries;
  use crate::extractors::FromRequest;
  use crate::extractors::json::Json;
  use crate::extractors::params::Params;
  use crate::router_state::MatchedPath;
  use crate::types::Request;

  struct Custom;

  impl<'a> FromRequest<'a> for Custom {
    type Error = Infallible;

    fn from_request(
      _req: &'a mut Request,
    ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a {
      std::future::ready(Ok(Custom))
    }
  }

  type Ids = Params<HashMap<String, String>>;

  #[test]
  fn handlers_need_the_entries_their_extractors_list() {
    assert_eq!(
      BoxHandler::new::<_, ()>(|| async { "ok" }).entries(),
      Entries::NONE
    );
    let path = BoxHandler::new::<_, (MatchedPath,)>(|_: MatchedPath| async { "ok" });
    assert_eq!(path.entries(), Entries::MATCHED_PATH);
    let both = BoxHandler::new::<_, (Ids, Json<serde_json::Value>)>(
      |_: Ids, _: Json<serde_json::Value>| async { "ok" },
    );
    assert_eq!(
      both.entries(),
      Entries::PARAMS
        .union(Entries::BODY_LIMIT)
        .union(Entries::SIMD_JSON)
    );
  }

  #[test]
  fn raw_requests_and_unannotated_extractors_need_every_entry() {
    let raw = BoxHandler::new::<_, (Request,)>(|_: Request| async { "ok" });
    assert_eq!(raw.entries(), Entries::ALL);
    let custom = BoxHandler::new::<_, (Custom,)>(|_: Custom| async { "ok" });
    assert_eq!(custom.entries(), Entries::ALL);
  }

  fn request_with_headers(capacity: usize) -> (Request, usize) {
    let mut headers = HeaderMap::with_capacity(capacity);
    headers.insert(HOST, HeaderValue::from_static("example.com"));
    let capacity = headers.capacity();
    let mut req = Request::new(TakoBody::empty());
    *req.headers_mut() = headers;
    (req, capacity)
  }

  #[tokio::test]
  async fn handler_without_arguments_answers_with_the_request_header_map() {
    let handler = BoxHandler::new::<_, ()>(|| async { "ok" });
    let (req, capacity) = request_with_headers(64);
    let resp = handler.call(req).await;
    assert_eq!(resp.headers().capacity(), capacity);
    assert!(!resp.headers().contains_key(HOST));
  }

  #[tokio::test]
  async fn handler_with_extractors_answers_with_the_request_header_map() {
    let handler =
      BoxHandler::new::<_, (MatchedPath,)>(
        |path: MatchedPath| async move { path.as_str().to_owned() },
      );
    let (mut req, capacity) = request_with_headers(64);
    req
      .extensions_mut()
      .insert(MatchedPath("/users/{id}".into()));
    let resp = handler.call(req).await;
    assert_eq!(resp.headers().capacity(), capacity);
    assert!(!resp.headers().contains_key(HOST));
  }
}
