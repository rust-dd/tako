//! Storage bounds once a router may be local: only a shared router needs a middleware's
//! future to be `Send`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::IntoMiddleware;
use super::Middleware;
use super::Next;
use super::Step;
use super::Storable;
use crate::router::Local;
use crate::router::Shared;
use crate::types::Request;
use crate::types::Response;

impl<W> Storable<Shared> for W
where
  W: Middleware<Shared, call(..): Send>,
{
  fn into_step(self) -> Step<Shared> {
    Step::middleware(Arc::new(
      move |req, next| -> Pin<Box<dyn Future<Output = Response> + Send>> {
        Box::pin(self.call(req, next))
      },
    ))
  }
}

impl<W: Middleware<Local>> Storable<Local> for W {
  fn into_step(self) -> Step<Local> {
    Step::middleware(Arc::new(
      move |req, next| -> Pin<Box<dyn Future<Output = Response>>> {
        Box::pin(self.call(req, next))
      },
    ))
  }
}

impl<W> IntoMiddleware for W
where
  W: Middleware<Shared, call(..): Send>,
{
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    let middleware = Arc::new(self);
    move |req, next| -> Pin<Box<dyn Future<Output = Response> + Send>> {
      Box::pin(middleware.call(req, next))
    }
  }
}
