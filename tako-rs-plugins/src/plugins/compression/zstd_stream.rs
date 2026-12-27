//! Zstandard for bodies that are compressed while they are sent.
//!
//! # Examples
//!
//! ```rust
//! # #[cfg(feature = "zstd")]
//! use tako::plugins::compression::zstd_stream::stream_zstd;
//! use tako::body::TakoBody;
//!
//! # #[cfg(feature = "zstd")]
//! # fn example() {
//! // Compress a response body with Zstandard level 3 (balanced)
//! let body = TakoBody::from("Hello, World! This is test content.");
//! let compressed = stream_zstd(body, 3);
//! # }
//! ```
#![cfg(feature = "zstd")]
#![cfg_attr(docsrs, doc(cfg(feature = "zstd")))]

use bytes::Bytes;
use http_body::Body;
use tako_rs_core::body::TakoBody;
use tako_rs_core::types::BoxError;
use zstd::stream::raw::CParameter;
use zstd::stream::raw::Encoder;
use zstd::stream::raw::InBuffer;
use zstd::stream::raw::Operation;
use zstd::stream::raw::OutBuffer;

use super::stream::Encode;
use super::stream::encode;

/// For events, which mostly resemble those just before: a sixth of level 3's memory.
const FOR_EVENTS: [CParameter; 3] = [
  CParameter::WindowLog(16),
  CParameter::HashLog(14),
  CParameter::ChainLog(14),
];

/// Sends what it has coded as soon as `body` has nothing more ready.
pub fn stream_zstd<B>(body: B, level: i32) -> TakoBody
where
  B: Body<Data = Bytes, Error = BoxError> + Send + 'static,
{
  encode(body, Encoder::new(level).expect("zstd encoder"))
}

/// [`stream_zstd`] for a stream of events, which stays open for long.
pub(super) fn stream_events(body: TakoBody, level: i32) -> TakoBody {
  let mut encoder = Encoder::new(level).expect("zstd encoder");
  for parameter in FOR_EVENTS {
    encoder.set_parameter(parameter).expect("zstd parameter");
  }
  encode(body, encoder)
}

impl Encode for Encoder<'static> {
  fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> std::io::Result<()> {
    let mut input = InBuffer::around(data);
    while input.pos() < data.len() {
      append(out, |out| self.run(&mut input, out))?;
    }
    Ok(())
  }

  fn flush(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    while append(out, |out| Operation::flush(self, out))? > 0 {}
    Ok(())
  }

  fn finish(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    while append(out, |out| Operation::finish(self, out, true))? > 0 {}
    Ok(())
  }
}

/// Runs a step of the encoder that writes to the free end of `out`.
fn append(
  out: &mut Vec<u8>,
  step: impl FnOnce(&mut OutBuffer<'_, Vec<u8>>) -> std::io::Result<usize>,
) -> std::io::Result<usize> {
  out.reserve(256);
  let len = out.len();
  step(&mut OutBuffer::around_pos(out, len))
}
