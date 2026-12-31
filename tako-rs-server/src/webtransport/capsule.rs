//! Session close signalling on the CONNECT stream
//! (draft-ietf-webtrans-http3, section 5).

use std::fmt;

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use tako_rs_proto::h3::varint;

const CLOSE_WEBTRANSPORT_SESSION: u64 = 0x2843;
/// The draft caps the close reason at 1024 bytes.
const MAX_REASON_LEN: usize = 1024;
/// Capsules the server does not act on are skipped, but a client may not
/// make it buffer more than this much of one.
const MAX_CAPSULE_LEN: usize = 16 * 1024;

/// How a WebTransport session ended; code 0 and an empty reason when the client gave none or the
/// connection went away.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebTransportClose {
  /// Application error code.
  pub code: u32,
  /// Human-readable reason, at most 1024 bytes.
  pub reason: String,
}

impl fmt::Display for WebTransportClose {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "session closed with code {}", self.code)?;
    if !self.reason.is_empty() {
      write!(formatter, ": {}", self.reason)?;
    }
    Ok(())
  }
}

impl std::error::Error for WebTransportClose {}

/// Encodes a `CLOSE_WEBTRANSPORT_SESSION` capsule, trimming the reason to
/// 1024 bytes on a character boundary.
pub(crate) fn encode_close(code: u32, reason: &str) -> (Bytes, String) {
  let mut end = reason.len().min(MAX_REASON_LEN);
  while !reason.is_char_boundary(end) {
    end -= 1;
  }
  let reason = &reason[..end];
  let mut capsule = BytesMut::with_capacity(16 + reason.len());
  varint::encode(CLOSE_WEBTRANSPORT_SESSION, &mut capsule);
  varint::encode(4 + reason.len() as u64, &mut capsule);
  capsule.put_u32(code);
  capsule.put_slice(reason.as_bytes());
  (capsule.freeze(), reason.to_owned())
}

/// The session's end in the capsules `buffer` holds, if one is complete; the rest stays for
/// the next call. A client may not make the server buffer more than one capsule's limit.
pub(crate) fn find_close(buffer: &mut BytesMut) -> Option<WebTransportClose> {
  while let Some((kind, payload)) = next_capsule(buffer) {
    if kind == CLOSE_WEBTRANSPORT_SESSION {
      return Some(parse_close(payload));
    }
  }
  (buffer.len() > MAX_CAPSULE_LEN).then(WebTransportClose::default)
}

fn parse_close(mut payload: Bytes) -> WebTransportClose {
  if payload.remaining() < 4 {
    return WebTransportClose::default();
  }
  let code = payload.get_u32();
  WebTransportClose {
    code,
    reason: String::from_utf8_lossy(&payload).into_owned(),
  }
}

/// Splits one complete capsule off `buffer`, if it holds one.
fn next_capsule(buffer: &mut BytesMut) -> Option<(u64, Bytes)> {
  let (kind, a) = varint::decode(buffer)?;
  let (len, b) = varint::decode(&buffer[a..])?;
  let len = usize::try_from(len).ok()?;
  if buffer.len() - a - b < len {
    return None;
  }
  buffer.advance(a + b);
  Some((kind, buffer.split_to(len).freeze()))
}

#[cfg(test)]
mod tests {
  use bytes::BytesMut;

  use super::*;

  #[test]
  fn close_capsules_round_trip_and_trim_the_reason() {
    let (capsule, reason) = encode_close(7, "bye");
    assert_eq!(reason, "bye");
    let mut buffer = BytesMut::from(&capsule[..]);
    let (kind, payload) = next_capsule(&mut buffer).unwrap();
    assert_eq!(kind, CLOSE_WEBTRANSPORT_SESSION);
    assert!(buffer.is_empty());
    assert_eq!(
      parse_close(payload),
      WebTransportClose {
        code: 7,
        reason: "bye".into(),
      }
    );

    let (_, reason) = encode_close(0, &"é".repeat(600));
    assert!(reason.len() <= MAX_REASON_LEN && reason.chars().all(|c| c == 'é'));
  }

  #[test]
  fn partial_capsules_wait_for_the_rest() {
    let (capsule, _) = encode_close(1, "later");
    let mut buffer = BytesMut::from(&capsule[..capsule.len() - 1]);
    assert!(next_capsule(&mut buffer).is_none());
    buffer.extend_from_slice(&capsule[capsule.len() - 1..]);
    assert!(next_capsule(&mut buffer).is_some());
  }
}
