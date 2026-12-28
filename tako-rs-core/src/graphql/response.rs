use async_graphql::BatchResponse as GqlBatchResponse;

use crate::extractors::json::Json;
use crate::responder::Responder;
use crate::types::Response;

/// Sends an `async_graphql::Response` as an `application/json` body.
pub struct GraphQLResponse(pub async_graphql::Response);

impl From<async_graphql::Response> for GraphQLResponse {
  fn from(value: async_graphql::Response) -> Self {
    Self(value)
  }
}

impl Responder for GraphQLResponse {
  fn into_response(self) -> Response {
    Json(self.0).into_response()
  }
}

/// Sends an `async_graphql::BatchResponse` as an `application/json` body.
pub struct GraphQLBatchResponse(pub GqlBatchResponse);

impl From<GqlBatchResponse> for GraphQLBatchResponse {
  fn from(value: GqlBatchResponse) -> Self {
    Self(value)
  }
}

impl Responder for GraphQLBatchResponse {
  fn into_response(self) -> Response {
    Json(self.0).into_response()
  }
}
