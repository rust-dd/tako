//! DEFLATE for bodies that are compressed while they are sent.
//!
//! # Examples
//!
//! ```rust
//! use tako::plugins::compression::deflate_stream::stream_deflate;
//! use tako::body::TakoBody;
//!
//! // Compress a response body with DEFLATE level 6
//! let body = TakoBody::from("Hello, World! This is test content.");
//! let compressed = stream_deflate(body, 6);
//! ```

use bytes::Bytes;
use flate2::Compress;
use flate2::Compression;
use flate2::FlushCompress;
use http_body::Body;
use tako_rs_core::body::TakoBody;
use tako_rs_core::types::BoxError;

use super::encoder::FAST_ZLIB_HEADER;
use super::encoder::zlib;
use super::fast;
use super::stream::Encode;
use super::stream::encode;

/// Zlib-wrapped, as the HTTP `deflate` coding requires. Sends what it has coded as soon as `body`
/// has nothing more ready.
pub fn stream_deflate<B>(body: B, level: u32) -> TakoBody
where
  B: Body<Data = Bytes, Error = BoxError> + Send + 'static,
{
  if level == 1 {
    encode(body, FastZlib::default())
  } else {
    encode(body, Compress::new(Compression::new(level), true))
  }
}

impl Encode for Compress {
  fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> std::io::Result<()> {
    zlib(self, data, FlushCompress::None, out)
  }

  fn flush(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    zlib(self, &[], FlushCompress::Sync, out)
  }

  fn finish(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    zlib(self, &[], FlushCompress::Finish, out)
  }
}

#[derive(Default)]
struct FastZlib {
  stream: fast::Stream,
  /// `None` until the header is out.
  adler: Option<u32>,
}

impl FastZlib {
  fn adler(&mut self, out: &mut Vec<u8>) -> &mut u32 {
    self.adler.get_or_insert_with(|| {
      out.extend_from_slice(&FAST_ZLIB_HEADER);
      1
    })
  }
}

impl Encode for FastZlib {
  fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> std::io::Result<()> {
    let adler = self.adler(out);
    *adler = fast::adler32(*adler, data);
    self.stream.write(data, out);
    Ok(())
  }

  fn flush(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    self.adler(out);
    self.stream.flush(out);
    Ok(())
  }

  fn finish(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    let adler = *self.adler(out);
    self.stream.finish(out);
    out.extend_from_slice(&adler.to_be_bytes());
    Ok(())
  }
}
