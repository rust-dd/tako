use async_graphql::BatchResponse as GqlBatchResponse;
use async_graphql::CacheControl;
use http::HeaderMap;
use http::HeaderValue;
use http::header::CACHE_CONTROL;
use tako_rs_core::extractors::json::Json;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Response;

/// Sends an `async_graphql::Response` as an `application/json` body, with the headers its
/// resolvers set and, unless it has errors, its cache hint.
pub struct GraphQLResponse(pub async_graphql::Response);

impl From<async_graphql::Response> for GraphQLResponse {
  fn from(value: async_graphql::Response) -> Self {
    Self(value)
  }
}

impl Responder for GraphQLResponse {
  fn into_response(mut self) -> Response {
    let headers = std::mem::take(&mut self.0.http_headers);
    let cache = self.0.is_ok().then_some(self.0.cache_control);
    annotated(Json(self.0).into_response(), headers, cache)
  }
}

/// Sends an `async_graphql::BatchResponse` as an `application/json` body, with the headers and
/// the cache hint of its responses, as [`GraphQLResponse`] does.
pub struct GraphQLBatchResponse(pub GqlBatchResponse);

impl From<GqlBatchResponse> for GraphQLBatchResponse {
  fn from(value: GqlBatchResponse) -> Self {
    Self(value)
  }
}

impl Responder for GraphQLBatchResponse {
  fn into_response(self) -> Response {
    let headers = self.0.http_headers();
    let cache = self.0.is_ok().then(|| self.0.cache_control());
    annotated(Json(self.0).into_response(), headers, cache)
  }
}

fn annotated(mut response: Response, headers: HeaderMap, cache: Option<CacheControl>) -> Response {
  let hint = cache
    .and_then(|cache| cache.value())
    .and_then(|value| HeaderValue::try_from(value).ok());
  if let Some(hint) = hint {
    response.headers_mut().insert(CACHE_CONTROL, hint);
  }
  response.headers_mut().extend(headers);
  response
}
