use http::Version;
use tako_rs_proto::fields::RequestHead;

use crate::body::TakoBody;
use crate::types::Request;

/// Builds the request the router sees.
pub fn build(head: RequestHead, body: TakoBody, version: Version) -> Request {
  let mut request = Request::new(body);
  *request.method_mut() = head.method;
  *request.version_mut() = version;
  // The defaults `Request::new` sets own no memory, so they need no drop.
  std::mem::forget(std::mem::replace(request.uri_mut(), head.uri));
  std::mem::forget(std::mem::replace(request.headers_mut(), head.headers));
  request
}
