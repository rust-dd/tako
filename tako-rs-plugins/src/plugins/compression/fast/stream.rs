use super::BLOCK;
use super::Bits;
use super::Code;
use super::END_OF_BLOCK;
use super::Encoder;
use super::LAST_BLOCK;
use super::STORED_HEAD;
use super::WINDOW;
use super::stored;

/// A DEFLATE stream coded piece by piece, as the input arrives.
#[derive(Default)]
pub(in super::super) struct Stream {
  encoder: Encoder,
  /// The end of the input so far, at most twice as far back as a match can reach.
  window: Vec<u8>,
  bits: Bits,
  /// Whether the last block still takes codes.
  open: bool,
}

impl Stream {
  pub(in super::super) fn write(&mut self, data: &[u8], out: &mut Vec<u8>) {
    for piece in data.chunks(WINDOW) {
      if self.window.len() + piece.len() > 2 * WINDOW {
        let gone = self.window.len() - WINDOW;
        self.window.drain(..gone);
        self.encoder.start = self.encoder.start.wrapping_add(gone as u32);
      }
      let at = self.window.len();
      self.window.extend_from_slice(piece);

      let before = (out.len(), self.bits, self.open);
      if !self.open {
        self.bits.put(BLOCK);
        self.open = true;
      }
      self.bits = self.encoder.code(&self.window, at, self.bits, out);
      // The end of the block before and the padding can take two bytes more.
      if out.len() - before.0 > piece.len() + STORED_HEAD + 2 {
        out.truncate(before.0);
        (_, self.bits, self.open) = before;
        self.store(piece, out);
      }
    }
  }

  /// Ends on a whole byte. The empty stored block tells a client that waits for the end of a
  /// block to hand on what it has.
  pub(in super::super) fn flush(&mut self, out: &mut Vec<u8>) {
    self.store(&[], out);
  }

  pub(in super::super) fn finish(&mut self, out: &mut Vec<u8>) {
    self.close();
    self.bits.put(LAST_BLOCK);
    self.bits.put(END_OF_BLOCK);
    self.bits.align(out);
  }

  fn close(&mut self) {
    if std::mem::take(&mut self.open) {
      self.bits.put(END_OF_BLOCK);
    }
  }

  fn store(&mut self, piece: &[u8], out: &mut Vec<u8>) {
    self.close();
    self.bits.put(Code { bits: 0, len: 3 });
    self.bits.align(out);
    stored(piece, out);
  }
}
