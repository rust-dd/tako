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
#[cfg(local_router)]
mod local;

use std::future::Future;
use std::sync::Arc;

use futures_util::FutureExt;
use http::StatusCode;
use thread_local::ThreadLocal;

pub(crate) use self::future::HandlerFuture;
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

  /// Returns an unboxed future; `BoxHandler` erases its type without boxing small futures.
  #[cfg(not(local_router))]
  fn call(self, req: Request) -> impl Future<Output = Response> + Send + 'static;

  /// Returns an unboxed future, which only a shared router needs to be `Send`.
  #[cfg(local_router)]
  fn call(self, req: Request) -> impl Future<Output = Response> + 'static;

  /// The future `call` returns, erased; the extractor impls hand over the one they erased.
  #[doc(hidden)]
  fn call_erased(self, req: Request, _: private::Token) -> HandlerFuture<impl Sized>
  where
    Self: Sized,
  {
    HandlerFuture::of(self.call(req))
  }
}

mod private {
  /// Keeps `Handler::call_erased` out of other crates' reach.
  pub struct Token(pub(super) ());
}

/// A handler a router of mode `M` can run; a shared router's must have a `Send` future.
#[diagnostic::on_unimplemented(
  message = "`{Self}` is not a handler",
  label = "not a handler",
  note = "a handler is an `async fn`, or a closure that returns a future, with at most 12 arguments",
  note = "its arguments are extractors, and only the last one may read the body, as `Json` does",
  note = "its result implements `Responder`, and so does the error of a `Result`",
  note = "its future is `Send`, except on a local router",
  note = "`#[tako::handler]` on the function shows which of these is wrong"
)]
pub trait RouteHandler<T, M: Mode>: Handler<T> + Clone {
  #[doc(hidden)]
  fn into_box_handler(self) -> BoxHandler<M>;
}

#[cfg(not(local_router))]
impl<H: Handler<T> + Clone, T> RouteHandler<T, Shared> for H {
  #[allow(
    clippy::redundant_closure_for_method_calls,
    reason = "the method's type names `T`, which would then have to be 'static"
  )]
  fn into_box_handler(self) -> BoxHandler<Shared> {
    BoxHandler::erasing::<H, T>(self, |handler, req| handler.call_send(req))
  }
}

/// A handler with a `Send` future, which a router of any mode can run.
pub(crate) trait SendHandler<T>: Handler<T> + Clone {
  fn call_send(self, req: Request) -> HandlerFuture;
}

#[cfg(not(local_router))]
impl<H: Handler<T> + Clone, T> SendHandler<T> for H {
  fn call_send(self, req: Request) -> HandlerFuture {
    // SAFETY: `call`'s future is `Send` by the trait, and `call_erased` erases that future.
    unsafe { self.call_erased(req, private::Token(())).assume() }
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
    h.into_box_handler()
  }
}

impl<M: Mode> BoxHandler<M> {
  pub(crate) fn from_handler<H, T>(h: H) -> Self
  where
    H: RouteHandler<T, M>,
  {
    h.into_box_handler()
  }

  /// A handler whose future is `Send`, for routers of every mode.
  pub(crate) fn from_send<H, T>(h: H) -> Self
  where
    H: SendHandler<T>,
  {
    Self::erasing::<H, T>(h, |handler, req| handler.call_send(req).retag())
  }

  /// The one type-erasure point. A handler with captures is cloned from its thread's copy, so a
  /// capture whose clone counts per thread, as `ServeDir`'s does, stays off other threads' lines.
  fn erasing<H: Handler<T> + Clone, T>(
    handler: H,
    call: impl Fn(H, Request) -> HandlerFuture<M::Kind> + Send + Sync + 'static,
  ) -> Self {
    let inner: Erased<M::Kind> = if size_of::<H>() == 0 {
      Arc::new(move |req| call(handler.clone(), req))
    } else {
      let copies = ThreadLocal::<H>::new();
      Arc::new(move |req| call(copies.get_or(|| handler.clone()).clone(), req))
    };
    Self {
      inner,
      entries: H::ENTRIES,
      state: H::STATE,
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

/// The extractor impls; `$send` is `+ Send` unless a local router may run their futures.
macro_rules! impl_handlers {
  ($($send:tt)*) => {
    impl<F, Fut, R> Handler<()> for F
    where
      F: FnOnce() -> Fut + Clone + Send + Sync + 'static,
      Fut: Future<Output = R> $($send)* + 'static,
      R: Responder,
    {
      const ENTRIES: Entries = Entries::NONE;

      fn call(self, req: Request) -> impl Future<Output = Response> $($send)* + 'static {
        crate::recycle::recycle_parts(req.into_parts().0);
        async move { (self)().await.into_response() }
      }
    }

    impl_handler!([$($send)*]; T1);
    impl_handler!([$($send)*] T1, ; T2);
    impl_handler!([$($send)*] T1, T2, ; T3);
    impl_handler!([$($send)*] T1, T2, T3, ; T4);
    impl_handler!([$($send)*] T1, T2, T3, T4, ; T5);
    impl_handler!([$($send)*] T1, T2, T3, T4, T5, ; T6);
    impl_handler!([$($send)*] T1, T2, T3, T4, T5, T6, ; T7);
    impl_handler!([$($send)*] T1, T2, T3, T4, T5, T6, T7, ; T8);
    impl_handler!([$($send)*] T1, T2, T3, T4, T5, T6, T7, T8, ; T9);
    impl_handler!([$($send)*] T1, T2, T3, T4, T5, T6, T7, T8, T9, ; T10);
    impl_handler!([$($send)*] T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, ; T11);
    impl_handler!([$($send)*] T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, ; T12);
  };
}

macro_rules! impl_handler {
  ([$($send:tt)*] $($Part:ident,)* ; $Last:ident) => {
    impl<Func, Fut, $($Part,)* $Last> Handler<($($Part,)* $Last,)> for Func
    where
      Func: FnOnce($($Part,)* $Last) -> Fut + Clone + Send + Sync + 'static,
      Fut: Future<Output: Responder> $($send)* + 'static,
      $($Part: ExtractParts + 'static,)*
      $Last: Extract + 'static,
    {
      const ENTRIES: Entries = Entries::NONE
        $(.union(<$Part as ExtractParts>::ENTRIES))*
        .union(<$Last as Extract>::ENTRIES);
      const STATE: &'static [&'static [StateType]] =
        &[$(<$Part as ExtractParts>::STATE,)* <$Last as Extract>::STATE];

      fn call(self, req: Request) -> impl Future<Output = Response> $($send)* + 'static {
        self.call_erased(req, private::Token(()))
      }

      fn call_erased(self, req: Request, _: private::Token) -> HandlerFuture<impl Sized> {
        let buffered = req.body().is_buffered();
        let ready = $(<$Part as ExtractParts>::READY.now(buffered) &&)*
          <$Last as Extract>::READY.now(buffered);
        if !ready {
          return HandlerFuture::second(async move {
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
            (self)($($Part,)* last).await.into_response()
          });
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
        HandlerFuture::first(Responding {
          future: (self)($($Part,)* last),
        })
      }
    }
  };
}

#[cfg(not(local_router))]
impl_handlers!(+ Send);
#[cfg(local_router)]
impl_handlers!();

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
