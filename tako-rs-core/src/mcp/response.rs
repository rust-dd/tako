use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use futures_util::FutureExt;
use http::StatusCode;
use http_body::Body;
use http_body::Frame;
use http_body_util::BodyExt;
use http_body_util::combinators::BoxBody;
use tokio::runtime::Handle;

use super::within::Within;
use crate::body::TakoBody;
use crate::responder::Responder;
use crate::server_support::DrainSignal;
use crate::types::Response;

/// The SDK's answer as one of tako's: a single message is sent whole, a stream keeps to
/// `runtime` and ends once `drain` begins.
pub(super) fn convert(
  response: http::Response<BoxBody<Bytes, Infallible>>,
  runtime: Option<Handle>,
  drain: Option<&DrainSignal>,
) -> Response {
  // The SDK has logged the error; its answer would show the text to the client.
  if response.status() == StatusCode::INTERNAL_SERVER_ERROR {
    return (response.status(), "Internal Server Error").into_response();
  }
  response.map(|mut body| {
    if body.size_hint().exact().is_some()
      && let Some(Ok(whole)) = (&mut body).collect().now_or_never()
    {
      return TakoBody::from(whole.to_bytes());
    }
    let body = UntilDrained {
      body,
      drained: drain.map(|signal| Box::pin(signal.begun()) as _),
    };
    match runtime {
      Some(runtime) => TakoBody::new(Within::new(body, runtime)),
      None => TakoBody::new(body),
    }
  })
}

struct UntilDrained {
  body: BoxBody<Bytes, Infallible>,
  drained: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Body for UntilDrained {
  type Data = Bytes;
  type Error = Infallible;

  fn poll_frame(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
    let drained = self.drained.as_mut();
    if drained.is_some_and(|drained| drained.as_mut().poll(cx).is_ready()) {
      return Poll::Ready(None);
    }
    Pin::new(&mut self.body).poll_frame(cx)
  }
}
