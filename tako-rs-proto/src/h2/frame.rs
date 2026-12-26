//! HTTP/2 frames (RFC 9113, sections 4 and 6).

use bytes::Buf;
use bytes::Bytes;

use super::Reason;

mod decode;
mod encode;

pub use decode::decode;
pub use encode::data;
pub use encode::data_head;
pub use encode::goaway;
pub use encode::headers;
pub use encode::ping;
pub use encode::rst_stream;
pub use encode::settings;
pub use encode::settings_ack;
pub use encode::window_update;

/// The client connection preface (RFC 9113, section 3.4).
pub const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
/// Length of the fixed frame header.
pub const HEADER_LEN: usize = 9;

pub(crate) const DATA: u8 = 0x0;
pub(crate) const HEADERS: u8 = 0x1;
pub(crate) const PRIORITY: u8 = 0x2;
pub(crate) const RST_STREAM: u8 = 0x3;
pub(crate) const SETTINGS: u8 = 0x4;
pub(crate) const PUSH_PROMISE: u8 = 0x5;
pub(crate) const PING: u8 = 0x6;
pub(crate) const GOAWAY: u8 = 0x7;
pub(crate) const WINDOW_UPDATE: u8 = 0x8;
pub(crate) const CONTINUATION: u8 = 0x9;

pub(crate) const END_STREAM: u8 = 0x1;
pub(crate) const ACK: u8 = 0x1;
pub(crate) const END_HEADERS: u8 = 0x4;
pub(crate) const PADDED: u8 = 0x8;
pub(crate) const PRIORITY_FLAG: u8 = 0x20;

/// One decoded frame. Payloads are slices of the receive buffer, not copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
  Data(Data),
  Headers(Headers),
  Priority {
    stream_id: u32,
    priority: Priority,
  },
  RstStream {
    stream_id: u32,
    reason: Reason,
  },
  Settings(SettingsFrame),
  PushPromise {
    stream_id: u32,
  },
  Ping {
    ack: bool,
    payload: [u8; 8],
  },
  GoAway {
    last_stream_id: u32,
    reason: Reason,
    debug: Bytes,
  },
  WindowUpdate {
    stream_id: u32,
    increment: u32,
  },
  Continuation {
    stream_id: u32,
    block: Bytes,
    end_headers: bool,
  },
  /// A frame type RFC 9113 says to ignore.
  Unknown {
    kind: u8,
    stream_id: u32,
  },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Data {
  pub stream_id: u32,
  pub payload: Bytes,
  /// Length counted against flow control, padding included.
  pub flow_len: u32,
  pub end_stream: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headers {
  pub stream_id: u32,
  /// The HPACK-encoded field block fragment.
  pub block: Bytes,
  pub end_stream: bool,
  pub end_headers: bool,
  pub priority: Option<Priority>,
}

/// Priority signal; RFC 9113 deprecates it, so it is parsed only to validate and skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Priority {
  pub dependency: u32,
  pub exclusive: bool,
  pub weight: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsFrame {
  Ack,
  Params(SettingsParams),
}

/// The raw parameters of a SETTINGS frame, applied in order with [`super::Settings::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsParams(Bytes);

impl SettingsParams {
  pub fn iter(&self) -> impl Iterator<Item = (u16, u32)> + '_ {
    let mut raw = self.0.clone();
    std::iter::from_fn(move || (raw.remaining() >= 6).then(|| (raw.get_u16(), raw.get_u32())))
  }
}

/// Why a frame was rejected: RFC 9113 decides whether it ends the connection or one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
  Connection(Reason),
  Stream { stream_id: u32, reason: Reason },
}
