//! Gzip for bodies that are compressed while they are sent.
//!
//! # Examples
//!
//! ```rust
//! use tako::plugins::compression::gzip_stream::stream_gzip;
//! use tako::body::TakoBody;
//!
//! // Compress a response body with gzip level 6
//! let body = TakoBody::from("Hello, World! This is test content.");
//! let compressed = stream_gzip(body, 6);
//! ```

use bytes::Bytes;
use flate2::Compress;
use flate2::Compression;
use flate2::Crc;
use http_body::Body;
use tako_rs_core::body::TakoBody;
use tako_rs_core::types::BoxError;

use super::encoder::GZIP_HEADER;
use super::fast;
use super::stream::Encode;
use super::stream::encode;

/// Sends what it has coded as soon as `body` has nothing more ready.
pub fn stream_gzip<B>(body: B, level: u32) -> TakoBody
where
  B: Body<Data = Bytes, Error = BoxError> + Send + 'static,
{
  if level == 1 {
    encode(body, FastGzip::default())
  } else {
    encode(body, Compress::new_gzip(Compression::new(level), 15))
  }
}

#[derive(Default)]
struct FastGzip {
  stream: fast::Stream,
  crc: Crc,
  begun: bool,
}

impl FastGzip {
  fn begin(&mut self, out: &mut Vec<u8>) {
    if !std::mem::replace(&mut self.begun, true) {
      out.extend_from_slice(&GZIP_HEADER);
    }
  }
}

impl Encode for FastGzip {
  fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> std::io::Result<()> {
    self.begin(out);
    self.crc.update(data);
    self.stream.write(data, out);
    Ok(())
  }

  fn flush(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    self.begin(out);
    self.stream.flush(out);
    Ok(())
  }

  fn finish(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
    self.begin(out);
    self.stream.finish(out);
    out.extend_from_slice(&self.crc.sum().to_le_bytes());
    out.extend_from_slice(&self.crc.amount().to_le_bytes());
    Ok(())
  }
}
