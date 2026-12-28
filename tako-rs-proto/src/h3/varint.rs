//! QUIC variable-length integers (RFC 9000, section 16).

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;

/// The largest value a varint holds, 2^62 - 1.
pub const MAX: u64 = (1 << 62) - 1;

/// The varint at the start of `buf` and its length, or `None` when `buf` ends first.
#[must_use]
pub fn decode(buf: &[u8]) -> Option<(u64, usize)> {
  let first = *buf.first()?;
  let value = match first >> 6 {
    0 => return Some((u64::from(first), 1)),
    1 => u64::from(u16::from_be_bytes(*buf.first_chunk::<2>()?)),
    2 => u64::from(u32::from_be_bytes(*buf.first_chunk::<4>()?)),
    _ => u64::from_be_bytes(*buf.first_chunk::<8>()?),
  };
  let len = 1 << (first >> 6);
  Some((value & (u64::MAX >> (66 - 8 * len)), len))
}

/// The bytes `value` takes in its shortest form.
#[must_use]
pub const fn size(value: u64) -> usize {
  if value < 1 << 6 {
    1
  } else if value < 1 << 14 {
    2
  } else if value < 1 << 30 {
    4
  } else {
    8
  }
}

/// Appends `value`, which must not exceed [`MAX`], in its shortest form.
pub fn encode(value: u64, out: &mut impl BufMut) {
  debug_assert!(value <= MAX, "varint out of range: {value}");
  match size(value) {
    1 => out.put_u8(value as u8),
    2 => out.put_u16(0x4000 | value as u16),
    4 => out.put_u32(0x8000_0000 | value as u32),
    _ => out.put_u64(0xc000_0000_0000_0000 | value),
  }
}

/// A varint that may arrive split across input chunks.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Partial {
  buf: [u8; 8],
  have: u8,
}

impl Partial {
  /// Reads one varint off `input`; `None` when `input` ran out first, its bytes kept for the
  /// next call.
  pub(crate) fn read(&mut self, input: &mut Bytes) -> Option<u64> {
    if self.have == 0
      && let Some((value, len)) = decode(input)
    {
      input.advance(len);
      return Some(value);
    }
    let first = if self.have == 0 {
      *input.first()?
    } else {
      self.buf[0]
    };
    let need = 1 << (first >> 6);
    let have = usize::from(self.have);
    let take = (need - have).min(input.len());
    self.buf[have..have + take].copy_from_slice(&input[..take]);
    input.advance(take);
    if have + take < need {
      self.have = (have + take) as u8;
      return None;
    }
    self.have = 0;
    decode(&self.buf[..need]).map(|(value, _)| value)
  }

  /// Some bytes of a varint were read, but not all.
  pub(crate) fn is_partial(&self) -> bool {
    self.have > 0
  }
}
