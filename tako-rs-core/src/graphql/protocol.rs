use std::str::FromStr;

use async_graphql::http::WebSocketProtocols;
use http::HeaderMap;
use http::StatusCode;
use http::header;

use crate::extractors::Entries;
use crate::extractors::FromRequest;
use crate::extractors::FromRequestParts;
use crate::extractors::Ready;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

/// The first `GraphQL` subprotocol the client offers in `Sec-WebSocket-Protocol`.
pub struct GraphQLProtocol(pub WebSocketProtocols);

#[derive(Debug)]
pub struct GraphQLProtocolRejection;

impl GraphQLProtocolRejection {
  const MESSAGE: &'static str = "Missing or invalid Sec-WebSocket-Protocol";
}

impl std::fmt::Display for GraphQLProtocolRejection {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(Self::MESSAGE)
  }
}

impl std::error::Error for GraphQLProtocolRejection {}

impl Responder for GraphQLProtocolRejection {
  fn into_response(self) -> Response {
    crate::responder::FrameworkGenerated::mark(
      (StatusCode::BAD_REQUEST, Self::MESSAGE).into_response(),
    )
  }
}

pub(super) fn negotiate(headers: &HeaderMap) -> Result<GraphQLProtocol, GraphQLProtocolRejection> {
  headers
    .get(header::SEC_WEBSOCKET_PROTOCOL)
    .and_then(|v| v.to_str().ok())
    .and_then(|protocols| {
      protocols
        .split(',')
        .find_map(|p| WebSocketProtocols::from_str(p.trim()).ok())
    })
    .map(GraphQLProtocol)
    .ok_or(GraphQLProtocolRejection)
}

impl<'a> FromRequestParts<'a> for GraphQLProtocol {
  type Error = GraphQLProtocolRejection;
  const ENTRIES: Entries = Entries::NONE;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut http::request::Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(negotiate(&parts.headers))
  }
}

impl<'a> FromRequest<'a> for GraphQLProtocol {
  type Error = GraphQLProtocolRejection;
  const ENTRIES: Entries = Entries::NONE;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(negotiate(req.headers()))
  }
}
