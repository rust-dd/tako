use std::future::Future;
use std::time::Duration;

use async_graphql::Data;
use async_graphql::Executor;
use async_graphql::Result as GqlResult;
use async_graphql::http::DefaultOnConnInitType;
use async_graphql::http::DefaultOnPingType;
use async_graphql::http::default_on_connection_init;
use async_graphql::http::default_on_ping;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::GraphQLWebSocket;
use super::websocket::OperationLimits;

/// Upgrades the request and serves `GraphQL` subscriptions over the negotiated subprotocol.
///
/// # Examples
///
/// ```rust,no_run
/// # use async_graphql::{Executor, futures_util};
/// # use tako::{graphql::GraphQLSubscription, router::Router, types::Request};
/// # fn mount(router: &mut Router, schema: impl Executor) {
/// router.get("/ws", async move |req: Request| GraphQLSubscription::new(req, schema.clone()));
/// # }
/// ```
pub struct GraphQLSubscription<E, OnConnInit = DefaultOnConnInitType, OnPing = DefaultOnPingType>
where
  E: Executor,
{
  request: Request,
  executor: E,
  data: Data,
  on_connection_init: OnConnInit,
  on_ping: OnPing,
  keepalive_timeout: Option<Duration>,
  limits: OperationLimits,
}

impl<E> GraphQLSubscription<E, DefaultOnConnInitType, DefaultOnPingType>
where
  E: Executor,
{
  pub fn new(request: Request, executor: E) -> Self {
    Self {
      request,
      executor,
      data: Data::default(),
      on_connection_init: default_on_connection_init,
      on_ping: default_on_ping,
      keepalive_timeout: None,
      limits: OperationLimits::default(),
    }
  }
}

impl<E, OnConnInit, OnPing> GraphQLSubscription<E, OnConnInit, OnPing>
where
  E: Executor,
{
  pub fn with_data(mut self, data: Data) -> Self {
    self.data = data;
    self
  }

  pub fn keepalive_timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
    self.keepalive_timeout = timeout.into();
    self
  }

  /// See [`GraphQLWebSocket::operation_limits`].
  pub fn operation_limits(mut self, max_operations: usize, max_bytes: usize) -> Self {
    self.limits = OperationLimits {
      operations: max_operations,
      bytes: max_bytes,
    };
    self
  }

  pub fn on_connection_init<F, Fut>(self, f: F) -> GraphQLSubscription<E, F, OnPing>
  where
    F: FnOnce(serde_json::Value) -> Fut + Send + 'static,
    Fut: Future<Output = GqlResult<Data>> + Send + 'static,
  {
    GraphQLSubscription {
      request: self.request,
      executor: self.executor,
      data: self.data,
      on_connection_init: f,
      on_ping: self.on_ping,
      keepalive_timeout: self.keepalive_timeout,
      limits: self.limits,
    }
  }

  pub fn on_ping<F, Fut>(self, f: F) -> GraphQLSubscription<E, OnConnInit, F>
  where
    F: FnOnce(Option<&Data>, Option<serde_json::Value>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = GqlResult<Option<serde_json::Value>>> + Send + 'static,
  {
    GraphQLSubscription {
      request: self.request,
      executor: self.executor,
      data: self.data,
      on_connection_init: self.on_connection_init,
      on_ping: f,
      keepalive_timeout: self.keepalive_timeout,
      limits: self.limits,
    }
  }
}

impl<E, OnConnInit, OnConnInitFut, OnPing, OnPingFut> Responder
  for GraphQLSubscription<E, OnConnInit, OnPing>
where
  E: Executor + Send + Sync + Clone + 'static,
  OnConnInit: FnOnce(serde_json::Value) -> OnConnInitFut + Send + 'static,
  OnConnInitFut: Future<Output = GqlResult<Data>> + Send + 'static,
  OnPing: FnOnce(Option<&Data>, Option<serde_json::Value>) -> OnPingFut + Clone + Send + 'static,
  OnPingFut: Future<Output = GqlResult<Option<serde_json::Value>>> + Send + 'static,
{
  fn into_response(self) -> Response {
    let accept = match tako_rs_ws::open(&self.request) {
      Ok(accept) => accept,
      Err(status) => return tako_rs_ws::rejection(status),
    };
    let protocol = match super::protocol::negotiate(self.request.headers()) {
      Ok(super::GraphQLProtocol(protocol)) => protocol,
      Err(rejection) => return rejection.into_response(),
    };
    let response = tako_rs_ws::switching(accept, Some(protocol.sec_websocket_protocol()));
    let Self {
      mut request,
      executor,
      data,
      on_connection_init,
      on_ping,
      keepalive_timeout,
      limits,
    } = self;
    let handover = match tako_rs_ws::Handover::take(&mut request) {
      Ok(handover) => handover,
      Err(status) => return tako_rs_ws::rejection(status),
    };
    if let Some(handover) = handover {
      tako_rs_ws::spawn_session(handover, move |socket| {
        GraphQLWebSocket::new(socket, executor, protocol)
          .with_data(data)
          .on_connection_init(on_connection_init)
          .on_ping(on_ping)
          .keepalive_timeout(keepalive_timeout)
          .limits(limits)
          .serve()
      });
    }
    response
  }
}
