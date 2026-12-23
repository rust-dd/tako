use bytes::BufMut;
use bytes::BytesMut;

use super::ACK;
use super::CONTINUATION;
use super::DATA;
use super::END_HEADERS;
use super::END_STREAM;
use super::GOAWAY;
use super::HEADER_LEN;
use super::HEADERS;
use super::PING;
use super::RST_STREAM;
use super::SETTINGS;
use super::WINDOW_UPDATE;
use crate::h2::Reason;

fn head(out: &mut BytesMut, len: usize, kind: u8, flags: u8, stream_id: u32) {
  debug_assert!(len < 1 << 24, "frame length {len} does not fit in 24 bits");
  out.put_uint(len as u64, 3);
  out.put_u8(kind);
  out.put_u8(flags);
  out.put_u32(stream_id);
}

/// Writes a DATA frame header only, so the payload can follow without a copy (vectored write).
pub fn data_head(out: &mut BytesMut, stream_id: u32, len: usize, end_stream: bool) {
  head(
    out,
    len,
    DATA,
    if end_stream { END_STREAM } else { 0 },
    stream_id,
  );
}

/// Writes a DATA frame; `payload` must fit the peer's maximum frame size.
pub fn data(out: &mut BytesMut, stream_id: u32, payload: &[u8], end_stream: bool) {
  out.reserve(HEADER_LEN + payload.len());
  data_head(out, stream_id, payload.len(), end_stream);
  out.put_slice(payload);
}

/// Writes a field block as HEADERS plus as many CONTINUATION frames as `max_frame_size` needs.
pub fn headers(
  out: &mut BytesMut,
  stream_id: u32,
  block: &[u8],
  end_stream: bool,
  max_frame_size: u32,
) {
  let max = max_frame_size as usize;
  let frames = block.len().div_ceil(max).max(1);
  out.reserve(block.len() + frames * HEADER_LEN);
  let mut chunks = block.chunks(max).peekable();
  let first = chunks.next().unwrap_or_default();
  let mut flags = if end_stream { END_STREAM } else { 0 };
  if chunks.peek().is_none() {
    flags |= END_HEADERS;
  }
  head(out, first.len(), HEADERS, flags, stream_id);
  out.put_slice(first);
  while let Some(chunk) = chunks.next() {
    let flags = if chunks.peek().is_none() {
      END_HEADERS
    } else {
      0
    };
    head(out, chunk.len(), CONTINUATION, flags, stream_id);
    out.put_slice(chunk);
  }
}

pub fn settings(out: &mut BytesMut, params: &[(u16, u32)]) {
  head(out, params.len() * 6, SETTINGS, 0, 0);
  for &(id, value) in params {
    out.put_u16(id);
    out.put_u32(value);
  }
}

pub fn settings_ack(out: &mut BytesMut) {
  head(out, 0, SETTINGS, ACK, 0);
}

pub fn ping(out: &mut BytesMut, ack: bool, payload: [u8; 8]) {
  head(out, 8, PING, if ack { ACK } else { 0 }, 0);
  out.put_slice(&payload);
}

pub fn goaway(out: &mut BytesMut, last_stream_id: u32, reason: Reason, debug: &[u8]) {
  head(out, 8 + debug.len(), GOAWAY, 0, 0);
  out.put_u32(last_stream_id);
  out.put_u32(reason.0);
  out.put_slice(debug);
}

pub fn rst_stream(out: &mut BytesMut, stream_id: u32, reason: Reason) {
  head(out, 4, RST_STREAM, 0, stream_id);
  out.put_u32(reason.0);
}

pub fn window_update(out: &mut BytesMut, stream_id: u32, increment: u32) {
  head(out, 4, WINDOW_UPDATE, 0, stream_id);
  out.put_u32(increment);
}
