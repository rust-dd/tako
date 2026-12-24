use crate::h3::Code;

/// Checks the peer's encoder stream: with a capacity of 0 allowed, the only valid instruction
/// is Set Dynamic Table Capacity to 0, the byte 0x20 (RFC 9204, section 4.3).
pub(crate) fn check_encoder_stream(input: &[u8]) -> Result<(), Code> {
  if input.iter().all(|&byte| byte == 0x20) {
    Ok(())
  } else {
    Err(Code::QPACK_ENCODER_STREAM_ERROR)
  }
}

/// Reads the peer's decoder stream (RFC 9204, section 4.4). We never send dynamic references,
/// so only Stream Cancellation is valid; it has nothing to cancel.
#[derive(Debug, Default)]
pub(crate) struct DecoderStream {
  /// Continuation bytes of a Stream Cancellation's stream ID read so far.
  continuation: Option<u8>,
}

impl DecoderStream {
  pub(crate) fn read(&mut self, input: &[u8]) -> Result<(), Code> {
    for &byte in input {
      if let Some(read) = &mut self.continuation {
        *read += 1;
        if byte & 0x80 == 0 {
          self.continuation = None;
        } else if *read == 9 {
          return Err(Code::QPACK_DECODER_STREAM_ERROR);
        }
      } else if byte & 0xc0 != 0x40 {
        return Err(Code::QPACK_DECODER_STREAM_ERROR);
      } else if byte & 0x3f == 0x3f {
        self.continuation = Some(0);
      }
    }
    Ok(())
  }
}
