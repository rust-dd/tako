use bytes::BufMut;

use super::Code;
use super::conn::Config;
use super::frame;
use super::varint;

pub(crate) const QPACK_MAX_TABLE_CAPACITY: u64 = 0x1;
pub(crate) const MAX_FIELD_SECTION_SIZE: u64 = 0x6;
pub(crate) const QPACK_BLOCKED_STREAMS: u64 = 0x7;
pub(crate) const ENABLE_CONNECT_PROTOCOL: u64 = 0x8;
pub(crate) const H3_DATAGRAM: u64 = 0x33;
/// The WebTransport identifiers the h3 crate negotiates, from draft-ietf-webtrans-http3-02.
pub(crate) const ENABLE_WEBTRANSPORT: u64 = 0x2b60_3742;
pub(crate) const WEBTRANSPORT_MAX_SESSIONS: u64 = 0x2b60_3743;
const GREASE: u64 = 0x1f * 0x7a7a + 0x21;

/// Parameters one SETTINGS frame may carry; real peers send fewer than ten.
const MAX_PARAMS: usize = 64;
/// The longest SETTINGS payload accepted: `MAX_PARAMS` pairs of eight-byte varints.
pub(crate) const MAX_PAYLOAD: u64 = MAX_PARAMS as u64 * 16;

/// The peer's SETTINGS (RFC 9114, section 7.2.4), starting from the protocol defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
  pub qpack_max_table_capacity: u64,
  /// `None` is unlimited.
  pub max_field_section_size: Option<u64>,
  pub qpack_blocked_streams: u64,
  pub enable_connect_protocol: bool,
  pub h3_datagram: bool,
  pub enable_webtransport: bool,
  pub webtransport_max_sessions: u64,
}

impl Settings {
  /// Parses a SETTINGS payload; unknown identifiers are ignored.
  pub(crate) fn decode(mut payload: &[u8]) -> Result<Self, Code> {
    let mut settings = Self::default();
    let mut seen = [0u64; MAX_PARAMS];
    let mut count = 0;
    while !payload.is_empty() {
      let (id, a) = varint::decode(payload).ok_or(Code::H3_FRAME_ERROR)?;
      let (value, b) = varint::decode(&payload[a..]).ok_or(Code::H3_FRAME_ERROR)?;
      payload = &payload[a + b..];
      if seen[..count].contains(&id) {
        return Err(Code::H3_SETTINGS_ERROR);
      }
      if count == MAX_PARAMS {
        return Err(Code::H3_EXCESSIVE_LOAD);
      }
      seen[count] = id;
      count += 1;
      settings.apply(id, value)?;
    }
    Ok(settings)
  }

  fn apply(&mut self, id: u64, value: u64) -> Result<(), Code> {
    match id {
      // HTTP/2 settings with no HTTP/3 counterpart (section 7.2.4.1).
      0x2..=0x5 => return Err(Code::H3_SETTINGS_ERROR),
      QPACK_MAX_TABLE_CAPACITY => self.qpack_max_table_capacity = value,
      MAX_FIELD_SECTION_SIZE => self.max_field_section_size = Some(value),
      QPACK_BLOCKED_STREAMS => self.qpack_blocked_streams = value,
      ENABLE_CONNECT_PROTOCOL => self.enable_connect_protocol = flag(value)?,
      H3_DATAGRAM => self.h3_datagram = flag(value)?,
      ENABLE_WEBTRANSPORT => self.enable_webtransport = value != 0,
      WEBTRANSPORT_MAX_SESSIONS => self.webtransport_max_sessions = value,
      _ => {}
    }
    Ok(())
  }
}

/// RFC 9220 and RFC 9297 allow only 0 and 1.
fn flag(value: u64) -> Result<bool, Code> {
  match value {
    0 => Ok(false),
    1 => Ok(true),
    _ => Err(Code::H3_SETTINGS_ERROR),
  }
}

/// Appends our SETTINGS frame. `QPACK_MAX_TABLE_CAPACITY` stays at its default of 0, so the
/// peer's encoder may not use a dynamic table.
pub(crate) fn encode(config: &Config, out: &mut impl BufMut) {
  let mut params = [(0, 0); 6];
  let mut count = 0;
  let mut push = |id: u64, value: u64| {
    params[count] = (id, value.min(varint::MAX));
    count += 1;
  };
  push(MAX_FIELD_SECTION_SIZE, config.max_field_section_size);
  if config.enable_connect_protocol {
    push(ENABLE_CONNECT_PROTOCOL, 1);
  }
  if config.enable_datagram {
    push(H3_DATAGRAM, 1);
  }
  if let Some(sessions) = config.webtransport_sessions {
    push(ENABLE_WEBTRANSPORT, 1);
    push(WEBTRANSPORT_MAX_SESSIONS, sessions);
  }
  if config.grease {
    push(GREASE, 0);
  }
  let params = &params[..count];
  let len = params
    .iter()
    .map(|&(id, value)| varint::size(id) + varint::size(value))
    .sum::<usize>();
  frame::head(frame::SETTINGS, len as u64, out);
  for &(id, value) in params {
    varint::encode(id, out);
    varint::encode(value, out);
  }
}
