use http::HeaderMap;
use http::header::CONNECTION;
use http::header::HeaderName;
use http::header::TE;
use http::header::TRANSFER_ENCODING;
use http::header::UPGRADE;
use http_body::Frame;
use http_body_util::BodyExt;

use crate::body::TakoBody;
use crate::types::Response;

/// Removes hop-by-hop fields from an HTTP/2 or HTTP/3 response and its trailers.
pub fn sanitize_response(mut response: Response) -> Response {
  let nominated = strip_connection_headers(response.headers_mut());
  if let Some(trailers) = response.body_mut().trailers_mut() {
    strip_connection_headers(trailers);
    for name in &nominated {
      trailers.remove(name);
    }
    return response;
  }
  if !response.body().is_buffered() {
    let body = std::mem::take(response.body_mut());
    *response.body_mut() =
      TakoBody::new(body.map_frame(move |frame| match frame.into_trailers() {
        Ok(mut trailers) => {
          strip_connection_headers(&mut trailers);
          for name in &nominated {
            trailers.remove(name);
          }
          Frame::trailers(trailers)
        }
        Err(frame) => frame,
      }));
  }
  response
}

const KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");
const PROXY_CONNECTION: HeaderName = HeaderName::from_static("proxy-connection");

fn is_hop_by_hop(name: &HeaderName) -> bool {
  [CONNECTION, TRANSFER_ENCODING, UPGRADE, TE].contains(name)
    || *name == KEEP_ALIVE
    || *name == PROXY_CONNECTION
}

fn strip_connection_headers(headers: &mut HeaderMap) -> Vec<HeaderName> {
  // Almost no response carries one, so one scan spares the hashing of six removals.
  if !headers.keys().any(is_hop_by_hop) {
    return Vec::new();
  }
  let nominated = headers
    .get_all(CONNECTION)
    .iter()
    .filter_map(|value| value.to_str().ok())
    .flat_map(|value| value.split(','))
    .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
    .collect::<Vec<_>>();
  for name in &nominated {
    headers.remove(name);
  }
  for name in [
    CONNECTION,
    KEEP_ALIVE,
    PROXY_CONNECTION,
    TRANSFER_ENCODING,
    UPGRADE,
    TE,
  ] {
    headers.remove(name);
  }
  nominated
}
