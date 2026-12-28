//! Brotli for bodies that are compressed while they are sent.
//!
//! # Examples
//!
//! ```rust
//! use tako::plugins::compression::brotli_stream::stream_brotli;
//! use tako::body::TakoBody;
//!
//! // Compress a response body with Brotli level 6
//! let body = TakoBody::from("Hello, World! This is test content.");
//! let compressed = stream_brotli(body, 6);
//! ```

use std::io::Write;

use brotli::CompressorWriter;
use brotli::enc::BrotliEncoderParams;
use bytes::Bytes;
use http_body::Body;
use tako_rs_core::body::TakoBody;
use tako_rs_core::types::BoxError;

use super::encoder::brotli_window;
use super::stream::Encode;
use super::stream::encode;

/// Window bits for a body of unknown length: the encoder's buffer is twice the window, 2 MiB here.
const WINDOW: i32 = 20;

/// Window bits for events, which mostly resemble those just before. A smaller window has the
/// levels from 5 up take 32 MiB for another hasher.
const EVENT_WINDOW: i32 = 17;

/// Sends what it has coded as soon as `body` has nothing more ready.
pub fn stream_brotli<B>(body: B, lvl: u32) -> TakoBody
where
  B: Body<Data = Bytes, Error = BoxError> + Send + 'static,
{
  let len = body.size_hint().exact();
  let window = len.map_or(WINDOW, |len| {
    brotli_window(usize::try_from(len).unwrap_or(usize::MAX))
  });
  encode(body, Brotli::new(lvl, window))
}

/// [`stream_brotli`] for a stream of events, which stays open for long.
pub(super) fn stream_events(body: TakoBody, lvl: u32) -> TakoBody {
  encode(body, Brotli::new(lvl, EVENT_WINDOW))
}

/// The writer is taken at the end, as only `into_inner` writes the last block.
struct Brotli(Option<CompressorWriter<Vec<u8>>>);

impl Brotli {
  fn new(lvl: u32, window: i32) -> Self {
    let params = BrotliEncoderParams {
      quality: lvl as i32,
      lgwin: window,
      ..Default::default()
    };
    Self(Some(CompressorWriter::with_params(
      Vec::new(),
      4096,
      &params,
    )))
  }

  /// Has `run` write to `out`.
  fn with(
    &mut self,
    out: &mut Vec<u8>,
    run: impl FnOnce(&mut CompressorWriter<Vec<u8>>) -> std::io::Result<()>,
  ) -> std::io::Result<()> {
    let Some(writer) = &mut self.0 else {
      return Ok(());
    };
    std::mem::swap(writer.get_mut(), out);
    let result = run(writer);
    std::mem::swap(writer.get_mut(), out);
    result
  }
}

impl Encode for Brotli {
  fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> std::io::Result<()> {
    self.with(out, |writer| writer.write_all(data))
  }

  fn flush(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    self.with(out, Write::flush)
  }

  fn finish(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    if let Some(mut writer) = self.0.take() {
      std::mem::swap(writer.get_mut(), out);
      *out = writer.into_inner();
    }
    Ok(())
  }
}
