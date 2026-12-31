//! Router modes: whether the futures of a router's handlers and middleware may move between
//! threads.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use super::Router;
use crate::handler::BoxHandler;
use crate::handler::SendCall;
use crate::handler::Sendable;
use crate::middleware::Next;
use crate::responder::Responder;
use crate::types::BoxMiddleware;
use crate::types::Request;
use crate::types::Response;

mod sealed {
  pub trait Sealed {}

  /// The kind of erased future that need not be `Send`.
  #[cfg(local_router)]
  pub struct NotSend(std::marker::PhantomData<*const ()>);
}

/// Whether a router's handler and middleware futures may move between threads: [`Shared`],
/// or [`Local`] with the `local-router` feature.
pub trait Mode: sealed::Sealed + Sized + Send + Sync + 'static {
  /// Marks erased handler futures; `Send` exactly when the futures must be.
  #[doc(hidden)]
  type Kind: MaybeSend + 'static;
  /// A boxed middleware future.
  #[doc(hidden)]
  type BoxFuture: Future<Output = Response> + MaybeSend + 'static;

  /// Starts the full pipeline for `req`.
  #[doc(hidden)]
  fn dispatch_boxed(router: Arc<Arc<Router<Self>>>, req: Request) -> Self::BoxFuture;

  /// Boxes a future that is `Send`, which every mode can run.
  #[doc(hidden)]
  fn box_send<F>(future: F) -> Self::BoxFuture
  where
    F: Future<Output = Response> + Send + 'static;

  /// Boxes the future of a closure.
  ///
  /// # Safety
  ///
  /// The closure must have [`ModeCall`] for this mode.
  #[doc(hidden)]
  unsafe fn box_called<F>(future: F) -> Self::BoxFuture
  where
    F: Future<Output = Response> + 'static;

  /// Runs a nested router's middleware ahead of the rest of the chain.
  #[doc(hidden)]
  fn nest(scope: Arc<Router<Self>>) -> BoxMiddleware<Self>;

  /// This router, as the one of its mode.
  #[doc(hidden)]
  fn into_any(router: Arc<Router<Self>>) -> AnyRouter;
}

/// The default mode: futures are `Send`, so any server, multi-threaded included, can run them.
pub enum Shared {}

/// Futures stay on the worker thread that started them, so they need not be `Send`; only
/// thread-per-core servers run them. A [`Locality`](super::Locality) for sessions, and with
/// `local-router` a router mode.
pub enum Local {}

/// A router of either mode.
#[doc(hidden)]
#[derive(Clone)]
pub enum AnyRouter {
  Shared(Arc<Router<Shared>>),
  #[cfg(local_router)]
  Local(Arc<Router<Local>>),
}

impl AnyRouter {
  /// Whether both are the same router, not only equal ones.
  pub fn is(&self, other: &Self) -> bool {
    self.address() == other.address()
  }

  fn address(&self) -> *const () {
    match self {
      Self::Shared(router) => Arc::as_ptr(router).cast(),
      #[cfg(local_router)]
      Self::Local(router) => Arc::as_ptr(router).cast(),
    }
  }
}

/// `Send` for shared routers' futures; any type under `local-router`, where the router's mode
/// decides.
#[doc(hidden)]
#[cfg(not(local_router))]
pub trait MaybeSend: Send {}
#[cfg(not(local_router))]
impl<T: Send> MaybeSend for T {}

#[doc(hidden)]
#[cfg(local_router)]
pub trait MaybeSend {}
#[cfg(local_router)]
impl<T> MaybeSend for T {}

/// Holds for a closure whose future a router of mode `M` can run: a `Send` one when shared, any
/// one when local.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
  message = "the future of `{Self}` is not `Send`",
  note = "only a local router takes a future that is not `Send`"
)]
pub trait ModeCall<M: Mode, Args> {}

impl<F: SendCall<Args>, Args> ModeCall<Shared, Args> for F {}

#[cfg(local_router)]
impl<F, Args> ModeCall<Local, Args> for F {}

pin_project_lite::pin_project! {
  /// A future whose output is turned into a response.
  pub(crate) struct Responding<F> {
    #[pin]
    pub(crate) future: F,
  }
}

impl<F: Future<Output: Responder>> Future for Responding<F> {
  type Output = Response;

  #[inline]
  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
    self.project().future.poll(cx).map(Responder::into_response)
  }
}

/// Implements [`Mode`] once per mode, so each body is checked with that mode's `Send` rule.
macro_rules! impl_mode {
  ($mode:ident, $kind:ty, $boxed:ty) => {
    impl sealed::Sealed for $mode {}

    impl Mode for $mode {
      type Kind = $kind;
      type BoxFuture = $boxed;

      fn dispatch_boxed(router: Arc<Arc<Router<Self>>>, req: Request) -> Self::BoxFuture {
        Box::pin(async move { router.dispatch_full(req).await })
      }

      fn box_send<F>(future: F) -> Self::BoxFuture
      where
        F: Future<Output = Response> + Send + 'static,
      {
        Box::pin(future)
      }

      unsafe fn box_called<F>(future: F) -> Self::BoxFuture
      where
        F: Future<Output = Response> + 'static,
      {
        // SAFETY: by the caller the future is `Send`, or the router is local.
        Box::pin(unsafe { Sendable::new(future) })
      }

      fn nest(scope: Arc<Router<Self>>) -> BoxMiddleware<Self> {
        Arc::new(move |req, next: Next<Self>| -> $boxed {
          let scope = Arc::clone(&scope);
          Box::pin(async move {
            let endpoint = BoxHandler::answering(move |req| next.clone().start(req).erased());
            scope.start_behind_middleware(req, endpoint).await
          })
        })
      }

      fn into_any(router: Arc<Router<Self>>) -> AnyRouter {
        AnyRouter::$mode(router)
      }
    }
  };
}

impl_mode!(Shared, (), Pin<Box<dyn Future<Output = Response> + Send>>);
#[cfg(local_router)]
impl_mode!(
  Local,
  sealed::NotSend,
  Pin<Box<dyn Future<Output = Response>>>
);
