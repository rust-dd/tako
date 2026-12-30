//! Storage bounds once a router may be local: only a shared router needs a middleware's
//! future to be `Send`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::Middleware;
use super::Step;
use super::Storable;
use crate::handler::Held;
use crate::handler::Lender;
use crate::router::Local;
use crate::router::Shared;
use crate::types::Response;

impl<W> Storable<Shared> for W
where
  W: Middleware<Shared, call(..): Send>,
{
  fn into_step(self) -> Step<Shared> {
    let lender = Lender::new(self);
    Step::middleware(Arc::new(
      move |req, next| -> Pin<Box<dyn Future<Output = Response> + Send>> {
        let call = |middleware: &'static W| middleware.call(req, next);
        // SAFETY: `call` can keep what it borrows for a caller's lifetime only in its future.
        Box::pin(unsafe { Held::start(lender.lease(), call) })
      },
    ))
  }
}

impl<W: Middleware<Local>> Storable<Local> for W {
  fn into_step(self) -> Step<Local> {
    let lender = Lender::new(self);
    Step::middleware(Arc::new(
      move |req, next| -> Pin<Box<dyn Future<Output = Response>>> {
        let call = |middleware: &'static W| middleware.call(req, next);
        // SAFETY: as above.
        Box::pin(unsafe { Held::start(lender.lease(), call) })
      },
    ))
  }
}
