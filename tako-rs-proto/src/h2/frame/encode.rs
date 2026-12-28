use bytes::BufMut;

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

fn head(out: &mut Vec<u8>, len: usize, kind: u8, flags: u8, stream_id: u32) {
  out.extend_from_slice(&head_bytes(len, kind, flags, stream_id));
}

fn head_bytes(len: usize, kind: u8, flags: u8, stream_id: u32) -> [u8; HEADER_LEN] {
  debug_assert!(len < 1 << 24, "frame length {len} does not fit in 24 bits");
  let mut head = [0; HEADER_LEN];
  head[..3].copy_from_slice(&(len as u32).to_be_bytes()[1..]);
  head[3] = kind;
  head[4] = flags;
  head[5..].copy_from_slice(&stream_id.to_be_bytes());
  head
}

/// Writes a DATA frame header only, so the payload can follow without a copy (vectored write).
pub fn data_head(out: &mut Vec<u8>, stream_id: u32, len: usize, end_stream: bool) {
  let flags = if end_stream { END_STREAM } else { 0 };
  head(out, len, DATA, flags, stream_id);
}

/// Writes the field block `encode` appends as HEADERS plus as many CONTINUATION frames as
/// `max_frame_size` needs.
pub fn headers(
  out: &mut Vec<u8>,
  stream_id: u32,
  end_stream: bool,
  max_frame_size: u32,
  encode: impl FnOnce(&mut Vec<u8>),
) {
  let max = max_frame_size as usize;
  let flags = if end_stream { END_STREAM } else { 0 };
  let start = out.len();
  let block = start + HEADER_LEN;
  out.extend_from_slice(&[0; HEADER_LEN]);
  encode(out);
  let len = out.len() - block;
  if len <= max {
    let head = head_bytes(len, HEADERS, flags | END_HEADERS, stream_id);
    out[start..block].copy_from_slice(&head);
    return;
  }
  let rest = out.split_off(block + max);
  out[start..block].copy_from_slice(&head_bytes(max, HEADERS, flags, stream_id));
  let mut chunks = rest.chunks(max).peekable();
  while let Some(chunk) = chunks.next() {
    let last = chunks.peek().is_none();
    let flags = if last { END_HEADERS } else { 0 };
    head(out, chunk.len(), CONTINUATION, flags, stream_id);
    out.extend_from_slice(chunk);
  }
}

pub fn settings(out: &mut Vec<u8>, params: &[(u16, u32)]) {
  head(out, params.len() * 6, SETTINGS, 0, 0);
  for &(id, value) in params {
    out.put_u16(id);
    out.put_u32(value);
  }
}

pub fn settings_ack(out: &mut Vec<u8>) {
  head(out, 0, SETTINGS, ACK, 0);
}

pub fn ping(out: &mut Vec<u8>, ack: bool, payload: [u8; 8]) {
  head(out, 8, PING, if ack { ACK } else { 0 }, 0);
  out.put_slice(&payload);
}

pub fn goaway(out: &mut Vec<u8>, last_stream_id: u32, reason: Reason, debug: &[u8]) {
  head(out, 8 + debug.len(), GOAWAY, 0, 0);
  out.put_u32(last_stream_id);
  out.put_u32(reason.0);
  out.put_slice(debug);
}

pub fn rst_stream(out: &mut Vec<u8>, stream_id: u32, reason: Reason) {
  head(out, 4, RST_STREAM, 0, stream_id);
  out.put_u32(reason.0);
}

pub fn window_update(out: &mut Vec<u8>, stream_id: u32, increment: u32) {
  head(out, 4, WINDOW_UPDATE, 0, stream_id);
  out.put_u32(increment);
}
