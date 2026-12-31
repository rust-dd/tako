use http::Version;
use tako_rs_proto::fields::RequestHead;

use super::UpgradeRegistry;
use crate::body::TakoBody;
use crate::types::Request;

/// Builds a request from its head. A CONNECT for a WebSocket carries `websockets` in its
/// extensions, for what answers it to open the stream.
pub fn build(
  head: RequestHead,
  body: TakoBody,
  version: Version,
  websockets: Option<&UpgradeRegistry>,
) -> Request {
  let mut request = Request::new(body);
  *request.method_mut() = head.method;
  *request.version_mut() = version;
  // The defaults `Request::new` sets own no memory, so they need no drop.
  std::mem::forget(std::mem::replace(request.uri_mut(), head.uri));
  std::mem::forget(std::mem::replace(request.headers_mut(), head.headers));
  if let Some(protocol) = head.protocol
    && let Some(registry) = websockets
    && protocol.eq_ignore_ascii_case(b"websocket")
  {
    request.extensions_mut().insert(registry.clone());
  }
  request
}
