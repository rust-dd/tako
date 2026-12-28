use super::Bits;
use super::Encoder;
use super::WINDOW;
use super::block::stored;

/// A DEFLATE stream coded as the input arrives.
#[derive(Default)]
pub(in super::super) struct Stream {
  encoder: Encoder,
  /// The end of the input so far, at most twice as far back as a match can reach.
  window: Vec<u8>,
  /// How much of the window is coded. The rest waits for more, to share a block with it.
  coded: usize,
  bits: Bits,
}

impl Stream {
  pub(in super::super) fn write(&mut self, mut data: &[u8], out: &mut Vec<u8>) {
    while !data.is_empty() {
      if self.window.len() == 2 * WINDOW {
        self.code(false, out);
        self.window.drain(..WINDOW);
        self.coded -= WINDOW;
        self.encoder.start = self.encoder.start.wrapping_add(WINDOW as u32);
      }
      let room = 2 * WINDOW - self.window.len();
      let (now, later) = data.split_at(data.len().min(room));
      self.window.extend_from_slice(now);
      data = later;
    }
  }

  /// Ends on a whole byte. The empty stored block tells a client that waits for the end of a
  /// block to hand on what it has.
  pub(in super::super) fn flush(&mut self, out: &mut Vec<u8>) {
    if self.coded < self.window.len() {
      self.code(false, out);
    }
    stored(&[], false, &mut self.bits, out);
  }

  pub(in super::super) fn finish(&mut self, out: &mut Vec<u8>) {
    self.code(true, out);
    self.bits.align(out);
  }

  fn code(&mut self, last: bool, out: &mut Vec<u8>) {
    let Self {
      encoder,
      window,
      coded,
      bits,
    } = self;
    encoder.blocks(window, *coded, last, bits, out);
    *coded = window.len();
  }
}
