//! Server and connection lifecycle signals for transports to emit; the router emits the
//! request signals itself.

use std::fmt::Display;

use super::arbiter::SignalArbiter;
use super::arbiter::app_signals;
use super::signal::Signal;
use super::signal::ids;

/// Emits `server.started` with `addr`, `transport` and `tls` metadata.
pub async fn emit_server_started(addr: &str, transport: &str, tls: bool) {
  SignalArbiter::emit_app(
    Signal::with_capacity(ids::SERVER_STARTED, 3)
      .meta("addr", addr)
      .meta("transport", transport)
      .meta("tls", if tls { "true" } else { "false" }),
  )
  .await;
}

/// Emits `server.stopped`; call it once a listener stopped accepting and its connections drained.
pub async fn emit_server_stopped(addr: &str, transport: &str, tls: bool) {
  SignalArbiter::emit_app(
    Signal::with_capacity(ids::SERVER_STOPPED, 3)
      .meta("addr", addr)
      .meta("transport", transport)
      .meta("tls", if tls { "true" } else { "false" }),
  )
  .await;
}

/// Emits `connection.opened` with `remote_addr`, `tls` and, if known, `protocol` metadata;
/// without a listener the address is not even formatted.
pub async fn emit_connection_opened(remote_addr: impl Display, tls: bool, protocol: Option<&str>) {
  emit_connection(ids::CONNECTION_OPENED, remote_addr, tls, protocol).await;
}

/// Emits `connection.closed` with the metadata of [`emit_connection_opened`].
pub async fn emit_connection_closed(remote_addr: impl Display, tls: bool, protocol: Option<&str>) {
  emit_connection(ids::CONNECTION_CLOSED, remote_addr, tls, protocol).await;
}

async fn emit_connection(
  id: &'static str,
  remote_addr: impl Display,
  tls: bool,
  protocol: Option<&str>,
) {
  if !app_signals().has_listeners() {
    return;
  }
  let mut sig = Signal::with_capacity(id, 3)
    .meta("remote_addr", remote_addr.to_string())
    .meta("tls", if tls { "true" } else { "false" });
  if let Some(p) = protocol {
    sig = sig.meta("protocol", p);
  }
  SignalArbiter::emit_app(sig).await;
}
