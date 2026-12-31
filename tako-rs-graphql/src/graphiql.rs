//! `GraphiQL` IDE page for a `GraphQL` endpoint.

use tako_rs_core::responder::Responder;
use tako_rs_core::responder::html;
use tako_rs_core::types::Response;

/// The `GraphiQL` HTML page built by [`graphiql`].
pub struct GraphiQL(pub(crate) String);

impl Responder for GraphiQL {
  fn into_response(self) -> Response {
    html(self.0)
  }
}

/// Builds the IDE page for `endpoint`; subscriptions go to the WebSocket `subscription_endpoint`.
pub fn graphiql(endpoint: &str, subscription_endpoint: Option<&str>) -> GraphiQL {
  let mut builder = async_graphql::http::GraphiQLSource::build().endpoint(endpoint);
  if let Some(ws) = subscription_endpoint {
    builder = builder.subscription_endpoint(ws);
  }
  GraphiQL(builder.finish())
}
