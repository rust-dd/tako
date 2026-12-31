use tako_rs_core::body::TakoBody;
use tako_rs_core::types::Request;

use super::WebSocketUpgrade;

fn request() -> Request {
  http::Request::builder()
    .header("host", "localhost")
    .header("connection", "upgrade")
    .header("upgrade", "websocket")
    .header("sec-websocket-version", "13")
    .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
    .body(TakoBody::empty())
    .unwrap()
}

#[test]
fn invalid_buffer_sizes_are_rejected_before_upgrading() {
  for size in [0, 65_537, usize::MAX] {
    let (response, session) = WebSocketUpgrade::new(request(), |_| async {})
      .read_buffer_size(size)
      .accept();
    assert_eq!(
      response.status(),
      http::StatusCode::INTERNAL_SERVER_ERROR,
      "{size}"
    );
    assert!(session.is_none());
  }
}

#[test]
fn unrepresentable_limits_are_rejected_before_upgrading() {
  let upgrades = [
    WebSocketUpgrade::new(request(), handler).max_frame_size(usize::MAX),
    WebSocketUpgrade::new(request(), handler).max_message_size(usize::MAX),
    WebSocketUpgrade::new(request(), handler).write_buffer_size(usize::MAX),
  ];
  for upgrade in upgrades {
    let (response, session) = upgrade.accept();
    assert_eq!(response.status(), http::StatusCode::INTERNAL_SERVER_ERROR);
    assert!(session.is_none());
  }
}

async fn handler(_: crate::WebSocket) {}

#[test]
fn an_upgrade_requested_before_shutdown_is_rejected_if_it_finishes_during_drain() {
  let supervisor = tako_rs_io::conn::UpgradeSupervisor::default();
  let mut request = request();
  let (_sender, upgrade) = tako_rs_core::upgrade::pending();
  request.extensions_mut().insert(upgrade);
  request.extensions_mut().insert(supervisor.registry());
  let pending = WebSocketUpgrade::new(request, handler);

  supervisor.trigger();
  let (response, session) = pending.accept();
  assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
  assert!(session.is_none());
}

#[test]
fn a_protocol_from_a_later_header_is_returned_in_the_upgrade() {
  let mut request = request();
  request.headers_mut().append(
    http::header::SEC_WEBSOCKET_PROTOCOL,
    http::HeaderValue::from_static("other"),
  );
  request.headers_mut().append(
    http::header::SEC_WEBSOCKET_PROTOCOL,
    http::HeaderValue::from_static("chat"),
  );
  let (response, _) = WebSocketUpgrade::new(request, handler)
    .protocols(["chat"])
    .accept();
  assert_eq!(response.status(), http::StatusCode::SWITCHING_PROTOCOLS);
  assert_eq!(
    response.headers().get(http::header::SEC_WEBSOCKET_PROTOCOL),
    Some(&http::HeaderValue::from_static("chat"))
  );
}

#[test]
fn zero_payload_limits_and_write_through_are_valid() {
  let (response, _) = WebSocketUpgrade::new(request(), handler)
    .max_frame_size(0)
    .max_message_size(0)
    .read_buffer_size(1)
    .write_buffer_size(0)
    .accept();
  assert_eq!(response.status(), http::StatusCode::SWITCHING_PROTOCOLS);
}
