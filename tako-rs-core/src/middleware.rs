//! [`Next`], the rest of a middleware chain, and the [`Middleware`] and [`Hook`] traits for named
//! middleware.
//!
//! # Examples
//!
//! ```rust
//! use tako::{middleware::Next, types::{Request, Response}};
//! use std::{pin::Pin, future::Future};
//!
//! async fn middleware(req: Request, next: Next) -> Response {
//!     // Your logic here
//!     next.run(req).await
//! }
//! ```

mod hook;
#[cfg(local_router)]
mod local;
mod run;

use std::future::Future;
#[cfg(not(local_router))]
use std::pin::Pin;
use std::sync::Arc;

use http::StatusCode;

pub use self::hook::After;
pub(crate) use self::hook::ErasedHook;
pub use self::hook::Hook;
use self::run::Entered;
use self::run::Run;
pub(crate) use self::run::Started;
use crate::extractors::Entries;
use crate::handler::BoxHandler;
use crate::handler::Free;
use crate::handler::HandlerFuture;
use crate::handler::Held;
use crate::handler::Lender;
use crate::handler::Loan;
use crate::handler::is_free;
use crate::responder::Responder;
use crate::router::Chain;
use crate::router::Mode;
use crate::router::ModeCall;
use crate::router::Responding;
use crate::router::Shared;
use crate::router::empty_status_response;
use crate::types::BoxMiddleware;
use crate::types::Request;
use crate::types::Response;

/// Middleware written once for routers of every mode; register it with `Router::wrap`.
///
/// The future must not borrow `self`: clone what it needs first.
///
/// # Examples
///
/// ```rust
/// use std::future::Future;
/// use tako::middleware::{Middleware, Next};
/// use tako::router::{Mode, Router};
/// use tako::types::{Request, Response};
///
/// struct Tag(&'static str);
///
/// impl<M: Mode> Middleware<M> for Tag {
///     fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
///         let tag = self.0;
///         async move {
///             let mut response = next.run(req).await;
///             response.headers_mut().insert("x-tag", tag.parse().unwrap());
///             response
///         }
///     }
/// }
///
/// let router = Router::new();
/// router.wrap(Tag("v1"));
/// ```
pub trait Middleware<M: Mode = Shared>: Send + Sync + 'static {
  #[cfg(not(local_router))]
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + Send + 'static;

  /// Only a shared router needs the future to be `Send`.
  #[cfg(local_router)]
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static;
}

/// What `Router::wrap` takes: a [`Middleware`], whose futures must be `Send` on a shared
/// router, or a configuration that builds one.
#[diagnostic::on_unimplemented(
  message = "`{Self}` is not middleware",
  label = "cannot be wrapped around a route",
  note = "`wrap` takes a type with `Middleware`; a closure of a request and `Next` goes to `middleware`"
)]
pub trait Storable<M: Mode> {
  #[doc(hidden)]
  fn into_step(self) -> Step<M>;
}

#[cfg(not(local_router))]
impl<W: Middleware<Shared>> Storable<Shared> for W {
  fn into_step(self) -> Step<Shared> {
    Step::middleware(Arc::new(
      move |req, next| -> Pin<Box<dyn Future<Output = Response> + Send>> {
        Box::pin(self.call(req, next))
      },
    ))
  }
}

/// One step of a middleware chain: a middleware, which runs the rest itself, or a [`Hook`].
#[doc(hidden)]
pub struct Step<M: Mode>(StepKind<M>);

enum StepKind<M: Mode> {
  Middleware(BoxMiddleware<M>),
  Hook(Arc<dyn ErasedHook<M>>),
}

impl<M: Mode> Clone for Step<M> {
  fn clone(&self) -> Self {
    Self(match &self.0 {
      StepKind::Middleware(middleware) => StepKind::Middleware(Arc::clone(middleware)),
      StepKind::Hook(hook) => StepKind::Hook(Arc::clone(hook)),
    })
  }
}

impl<M: Mode> Step<M> {
  pub(crate) fn middleware(middleware: BoxMiddleware<M>) -> Self {
    Self(StepKind::Middleware(middleware))
  }

  pub fn hook<H: Hook<M>>(hook: H) -> Self {
    Self(StepKind::Hook(Arc::new(hook)))
  }

  /// A closure registered with `Router::middleware` or `Route::middleware`.
  pub(crate) fn closure<F, R>(f: F) -> Self
  where
    F: AsyncFn(Request, Next<M>) -> R + ModeCall<M, (Request, Next<M>)> + Send + Sync + 'static,
    R: Responder,
  {
    Self::middleware(if const { is_free::<F>() } {
      let loan = Free::new(f);
      Arc::new(move |req, next| Self::run_closure(loan, req, next))
    } else {
      let lender = Lender::new(f);
      Arc::new(move |req, next| Self::run_closure(lender.lease(), req, next))
    })
  }

  fn run_closure<L, R>(loan: L, req: Request, next: Next<M>) -> M::BoxFuture
  where
    L: Loan<Closure: AsyncFn(Request, Next<M>) -> R + ModeCall<M, (Request, Next<M>)>>,
    R: Responder,
  {
    let call = |f: &'static L::Closure| Responding {
      future: f(req, next),
    };
    // SAFETY: a closure can keep its borrowed captures only in its future, and it has `ModeCall`.
    unsafe { M::box_called(Held::start(loan, call)) }
  }

  /// The request entries the step reads: every one for a middleware, which may run any
  /// extractor.
  pub(crate) fn entries(&self) -> Entries {
    match &self.0 {
      StepKind::Middleware(_) => Entries::ALL,
      StepKind::Hook(hook) => hook.entries(),
    }
  }

  pub(crate) fn hook_ref(&self) -> Option<&dyn ErasedHook<M>> {
    match &self.0 {
      StepKind::Hook(hook) => Some(hook.as_ref()),
      StepKind::Middleware(..) => None,
    }
  }
}

/// The rest of the chain; `next.run(req)` runs the remaining middleware, then the handler.
#[doc(alias = "next")]
pub struct Next<M: Mode = Shared> {
  /// Usually the worker thread's own copy, so cloning it touches no counter other cores use.
  pub(crate) chain: Arc<Chain<M>>,
  /// Position in the chain's middleware.
  pub(crate) index: usize,
  /// Runs instead of the chain's endpoint, as for the router's own redirects and 404s.
  pub(crate) endpoint: Option<BoxHandler<M>>,
}

impl<M: Mode> std::fmt::Debug for Next<M> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Next")
      .field(
        "middlewares_remaining",
        &self.chain.steps.len().saturating_sub(self.index),
      )
      .finish_non_exhaustive()
  }
}

impl<M: Mode> Clone for Next<M> {
  fn clone(&self) -> Self {
    Self {
      chain: Arc::clone(&self.chain),
      index: self.index,
      endpoint: self.endpoint.clone(),
    }
  }
}

impl<M: Mode> Next<M> {
  /// Executes the next middleware or endpoint in the chain.
  pub async fn run(self, req: Request) -> Response {
    self.start(req).await
  }

  /// Starts the next middleware or the endpoint, or the hooks before them, outside `run`'s
  /// future, so that future keeps no copy of its locals.
  #[inline]
  pub(crate) fn start(self, req: Request) -> Started<M> {
    let Self {
      chain,
      index,
      endpoint,
    } = self;
    match chain.steps.get(index).map(|step| &step.0) {
      Some(StepKind::Middleware(middleware)) => {
        let next = Self {
          chain: Arc::clone(&chain),
          index: index + 1,
          endpoint,
        };
        Started::Boxed {
          future: middleware(req, next),
        }
      }
      Some(StepKind::Hook(_)) => Self::start_hooks(chain, index, endpoint, req),
      None => {
        let future = if let Some(endpoint) = endpoint.as_ref().or(chain.endpoint.as_ref()) {
          endpoint.call(req)
        } else {
          tracing::error!("a middleware chain ran out without an endpoint");
          let response = empty_status_response(StatusCode::INTERNAL_SERVER_ERROR);
          HandlerFuture::sendable(std::future::ready(response))
        };
        Started::Handler { future }
      }
    }
  }

  /// Runs the `before` of each hook in the row at `index`, then starts the rest of the chain
  /// inside them.
  #[inline(never)]
  fn start_hooks(
    chain: Arc<Chain<M>>,
    index: usize,
    endpoint: Option<BoxHandler<M>>,
    mut req: Request,
  ) -> Started<M> {
    // Entered one by one, so a panic further on still drops the carries.
    let mut entered = Entered::new(Arc::clone(&chain), index);
    while !entered.is_full()
      && let Some(Step(StepKind::Hook(hook))) = chain.steps.get(entered.next())
    {
      match hook.before(&mut req) {
        Ok(carry) => entered.push(carry),
        Err(response) => {
          let run = Run::new(entered, Started::ready(response));
          return Started::Hooked { run };
        }
      }
    }
    let rest = Self {
      index: entered.next(),
      chain,
      endpoint,
    };
    let run = Run::new(entered, rest.start(req));
    Started::Hooked { run }
  }
}
