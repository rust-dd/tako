//! Router modes: whether the futures of a router's handlers and middleware may move between
//! threads.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use super::Router;
use crate::handler::BoxHandler;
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

  /// Runs a nested router's middleware ahead of the rest of the chain.
  #[doc(hidden)]
  fn nest(scope: Arc<Router<Self>>) -> BoxMiddleware<Self>;

  /// This router, as the one of its mode.
  #[doc(hidden)]
  fn into_any(router: Router<Self>) -> AnyRouter;
}

/// The default mode: futures are `Send`, so any server, multi-threaded included, can run them.
pub enum Shared {}

/// Futures stay on the worker thread that started them, so they need not be `Send`; only
/// thread-per-core servers run them. A [`Locality`](super::Locality) for sessions, and with
/// `local-router` a router mode.
pub enum Local {}

/// A router of either mode.
#[doc(hidden)]
pub enum AnyRouter {
  Shared(Router<Shared>),
  #[cfg(local_router)]
  Local(Router<Local>),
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

/// A future a router of mode `M` can box: a `Send` one when shared, any one when local.
pub trait IntoBoxFuture<M: Mode>: Future + Sized {
  #[doc(hidden)]
  fn into_box(self) -> M::BoxFuture;
}

impl<F> IntoBoxFuture<Shared> for F
where
  F: Future<Output: Responder> + Send + 'static,
{
  fn into_box(self) -> Pin<Box<dyn Future<Output = Response> + Send>> {
    Box::pin(Responding { future: self })
  }
}

#[cfg(local_router)]
impl<F> IntoBoxFuture<Local> for F
where
  F: Future<Output: Responder> + 'static,
{
  fn into_box(self) -> Pin<Box<dyn Future<Output = Response>>> {
    Box::pin(Responding { future: self })
  }
}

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

      fn nest(scope: Arc<Router<Self>>) -> BoxMiddleware<Self> {
        Arc::new(move |req, next: Next<Self>| -> $boxed {
          let scope = Arc::clone(&scope);
          Box::pin(async move {
            let endpoint = BoxHandler::<Self>::from_handler::<_, (Request,)>(move |req| {
              let next = next.clone();
              async move { next.run(req).await }
            });
            scope
              .run_with_global_middlewares_for_endpoint(req, endpoint)
              .await
          })
        })
      }

      fn into_any(router: Router<Self>) -> AnyRouter {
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
