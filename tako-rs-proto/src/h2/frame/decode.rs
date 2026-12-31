use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;

use super::ACK;
use super::CONTINUATION;
use super::DATA;
use super::Data;
use super::END_HEADERS;
use super::END_STREAM;
use super::Frame;
use super::FrameError;
use super::GOAWAY;
use super::HEADER_LEN;
use super::HEADERS;
use super::Headers;
use super::PADDED;
use super::PING;
use super::PRIORITY;
use super::PRIORITY_FLAG;
use super::PUSH_PROMISE;
use super::Priority;
use super::RST_STREAM;
use super::SETTINGS;
use super::SettingsFrame;
use super::SettingsParams;
use super::WINDOW_UPDATE;
use crate::h2::Reason;

const STREAM_ID_MASK: u32 = 0x7fff_ffff;

/// Splits one frame off the front of `buf`; `Ok(None)` means more bytes are needed.
///
/// A frame longer than `max_frame_size` is rejected from its header alone, so the payload is
/// never buffered.
///
/// # Errors
///
/// The connection or stream error RFC 9113 prescribes for a malformed frame. A rejected frame is
/// still consumed, so after a stream error decoding can continue.
pub fn decode(buf: &mut BytesMut, max_frame_size: u32) -> Result<Option<Frame>, FrameError> {
  if buf.len() < HEADER_LEN {
    return Ok(None);
  }
  let len = u32::from_be_bytes([0, buf[0], buf[1], buf[2]]);
  if len > max_frame_size {
    return Err(FrameError::Connection(Reason::FRAME_SIZE_ERROR));
  }
  let total = HEADER_LEN + len as usize;
  if buf.len() < total {
    buf.reserve(total - buf.len());
    return Ok(None);
  }
  let kind = buf[3];
  let flags = buf[4];
  let stream_id = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) & STREAM_ID_MASK;
  buf.advance(HEADER_LEN);
  let payload = buf.split_to(len as usize).freeze();
  let head = Head {
    kind,
    flags,
    stream_id,
  };
  head.parse(payload).map(Some)
}

struct Head {
  kind: u8,
  flags: u8,
  stream_id: u32,
}

impl Head {
  fn parse(&self, payload: Bytes) -> Result<Frame, FrameError> {
    match self.kind {
      DATA => self.data(payload),
      HEADERS => self.headers(payload),
      PRIORITY => self.priority(&payload),
      RST_STREAM => self.rst_stream(&payload),
      SETTINGS => self.settings(payload),
      PUSH_PROMISE => self
        .on_stream()
        .map(|stream_id| Frame::PushPromise { stream_id }),
      PING => self.ping(&payload),
      GOAWAY => self.goaway(payload),
      WINDOW_UPDATE => self.window_update(&payload),
      CONTINUATION => Ok(Frame::Continuation {
        stream_id: self.on_stream()?,
        block: payload,
        end_headers: self.has(END_HEADERS),
      }),
      kind => Ok(Frame::Unknown {
        kind,
        stream_id: self.stream_id,
      }),
    }
  }

  fn has(&self, flag: u8) -> bool {
    self.flags & flag != 0
  }

  fn on_stream(&self) -> Result<u32, FrameError> {
    match self.stream_id {
      0 => Err(connection(Reason::PROTOCOL_ERROR)),
      id => Ok(id),
    }
  }

  fn on_connection(&self) -> Result<(), FrameError> {
    match self.stream_id {
      0 => Ok(()),
      _ => Err(connection(Reason::PROTOCOL_ERROR)),
    }
  }

  fn data(&self, mut payload: Bytes) -> Result<Frame, FrameError> {
    let stream_id = self.on_stream()?;
    let flow_len = payload.len() as u32;
    self.strip_padding(&mut payload)?;
    Ok(Frame::Data(Data {
      stream_id,
      payload,
      flow_len,
      end_stream: self.has(END_STREAM),
    }))
  }

  fn headers(&self, mut payload: Bytes) -> Result<Frame, FrameError> {
    let stream_id = self.on_stream()?;
    self.strip_padding(&mut payload)?;
    let priority = if self.has(PRIORITY_FLAG) {
      if payload.len() < 5 {
        return Err(connection(Reason::FRAME_SIZE_ERROR));
      }
      let priority = read_priority(&mut payload);
      // A stream error would skip the field block, and the dynamic tables would no longer match.
      if priority.dependency == stream_id {
        return Err(connection(Reason::PROTOCOL_ERROR));
      }
      Some(priority)
    } else {
      None
    };
    Ok(Frame::Headers(Headers {
      stream_id,
      block: payload,
      end_stream: self.has(END_STREAM),
      end_headers: self.has(END_HEADERS),
      priority,
    }))
  }

  fn priority(&self, payload: &[u8]) -> Result<Frame, FrameError> {
    let stream_id = self.on_stream()?;
    if payload.len() != 5 {
      return Err(FrameError::Stream {
        stream_id,
        reason: Reason::FRAME_SIZE_ERROR,
      });
    }
    let priority = read_priority(&mut &payload[..]);
    if priority.dependency == stream_id {
      return Err(FrameError::Stream {
        stream_id,
        reason: Reason::PROTOCOL_ERROR,
      });
    }
    Ok(Frame::Priority {
      stream_id,
      priority,
    })
  }

  fn rst_stream(&self, payload: &[u8]) -> Result<Frame, FrameError> {
    let stream_id = self.on_stream()?;
    let code = fixed::<4>(payload)?;
    Ok(Frame::RstStream {
      stream_id,
      reason: Reason(u32::from_be_bytes(code)),
    })
  }

  fn settings(&self, payload: Bytes) -> Result<Frame, FrameError> {
    self.on_connection()?;
    if self.has(ACK) {
      return match payload.len() {
        0 => Ok(Frame::Settings(SettingsFrame::Ack)),
        _ => Err(connection(Reason::FRAME_SIZE_ERROR)),
      };
    }
    if !payload.len().is_multiple_of(6) {
      return Err(connection(Reason::FRAME_SIZE_ERROR));
    }
    Ok(Frame::Settings(SettingsFrame::Params(SettingsParams(
      payload,
    ))))
  }

  fn ping(&self, payload: &[u8]) -> Result<Frame, FrameError> {
    self.on_connection()?;
    Ok(Frame::Ping {
      ack: self.has(ACK),
      payload: fixed::<8>(payload)?,
    })
  }

  fn goaway(&self, mut payload: Bytes) -> Result<Frame, FrameError> {
    self.on_connection()?;
    if payload.len() < 8 {
      return Err(connection(Reason::FRAME_SIZE_ERROR));
    }
    let last_stream_id = payload.get_u32() & STREAM_ID_MASK;
    let reason = Reason(payload.get_u32());
    Ok(Frame::GoAway {
      last_stream_id,
      reason,
      debug: payload,
    })
  }

  fn window_update(&self, payload: &[u8]) -> Result<Frame, FrameError> {
    let increment = u32::from_be_bytes(fixed::<4>(payload)?) & STREAM_ID_MASK;
    if increment == 0 {
      return Err(match self.stream_id {
        0 => connection(Reason::PROTOCOL_ERROR),
        stream_id => FrameError::Stream {
          stream_id,
          reason: Reason::PROTOCOL_ERROR,
        },
      });
    }
    Ok(Frame::WindowUpdate {
      stream_id: self.stream_id,
      increment,
    })
  }

  fn strip_padding(&self, payload: &mut Bytes) -> Result<(), FrameError> {
    if !self.has(PADDED) {
      return Ok(());
    }
    if payload.is_empty() {
      return Err(connection(Reason::FRAME_SIZE_ERROR));
    }
    let pad = payload.get_u8() as usize;
    if pad > payload.len() {
      return Err(connection(Reason::PROTOCOL_ERROR));
    }
    payload.truncate(payload.len() - pad);
    Ok(())
  }
}

fn read_priority(payload: &mut impl Buf) -> Priority {
  let raw = payload.get_u32();
  Priority {
    dependency: raw & STREAM_ID_MASK,
    exclusive: raw & !STREAM_ID_MASK != 0,
    weight: payload.get_u8(),
  }
}

fn fixed<const N: usize>(payload: &[u8]) -> Result<[u8; N], FrameError> {
  <[u8; N]>::try_from(payload).map_err(|_| connection(Reason::FRAME_SIZE_ERROR))
}

const fn connection(reason: Reason) -> FrameError {
  FrameError::Connection(reason)
}
