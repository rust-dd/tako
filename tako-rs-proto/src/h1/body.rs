use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;

use super::Error;
use super::Framing;
use super::Limits;

const MAX_TRAILERS: usize = 64;

/// What [`BodyDecoder::decode`] took off the buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
  Data(Bytes),
  /// Trailer fields of a chunked body; the body has ended.
  Trailers(Vec<(Bytes, Bytes)>),
  End,
  NeedMore,
}

/// Reads one request body off the connection's receive buffer (RFC 9112, sections 6 and 7).
#[derive(Debug, Clone)]
pub struct BodyDecoder {
  state: State,
  limits: Limits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
  Length(u64),
  ChunkSize,
  ChunkData(u64),
  ChunkEnd,
  Trailers,
  Done,
}

impl BodyDecoder {
  #[must_use]
  pub fn new(framing: Framing, limits: Limits) -> Self {
    let state = match framing {
      Framing::None => State::Done,
      Framing::Length(len) => State::Length(len),
      Framing::Chunked => State::ChunkSize,
    };
    Self { state, limits }
  }

  #[must_use]
  pub fn is_done(&self) -> bool {
    self.state == State::Done
  }

  /// Body bytes still to come when the framing says how many; `None` for a chunked body.
  #[must_use]
  pub fn remaining(&self) -> Option<u64> {
    match self.state {
      State::Length(left) => Some(left),
      State::Done => Some(0),
      _ => None,
    }
  }

  /// Takes the whole body off `buf` when all of it is there, a chunked one without trailers,
  /// and it holds at most `max` bytes; `None` leaves `buf` and the decoder as they were.
  pub fn decode_buffered(&mut self, buf: &mut BytesMut, max: usize) -> Option<Bytes> {
    match self.state {
      State::Length(left) if left <= max as u64 && buf.len() as u64 >= left => {
        self.state = State::Done;
        Some(buf.split_to(left as usize).freeze())
      }
      State::ChunkSize => {
        let whole = self.buffered_chunks(buf, max)?;
        self.state = State::Done;
        let block = buf.split_to(whole.encoded).freeze();
        if let Some((start, len)) = whole.only {
          return Some(block.slice(start..start + len));
        }
        let mut data = BytesMut::with_capacity(whole.size);
        let mut at = 0;
        while let Some((start, len)) =
          next_chunk(&block, at, usize::MAX).filter(|&(_, len)| len > 0)
        {
          data.extend_from_slice(&block[start..start + len]);
          at = start + len + 2;
        }
        Some(data.freeze())
      }
      _ => None,
    }
  }

  /// Where a complete chunked body in `buf` ends; `None` when it is not all there, has trailer
  /// fields, holds more than `max` bytes or is not well formed.
  fn buffered_chunks(&self, buf: &[u8], max: usize) -> Option<Whole> {
    let mut whole = Whole {
      encoded: 0,
      size: 0,
      only: None,
    };
    let mut chunks = 0;
    loop {
      let (start, len) = next_chunk(buf, whole.encoded, self.limits.max_chunk_line)?;
      if len == 0 {
        // No trailer fields: the empty line ends the body.
        whole.encoded = start + 2;
        return (buf.get(start..whole.encoded)? == b"\r\n").then_some(whole);
      }
      whole.size = whole.size.checked_add(len)?;
      if whole.size > max || buf.get(start + len..start + len + 2)? != b"\r\n" {
        return None;
      }
      chunks += 1;
      whole.only = (chunks == 1).then_some((start, len));
      whole.encoded = start + len + 2;
    }
  }

  /// Takes the next piece of body off `buf`. Data comes out as slices of the buffer.
  ///
  /// # Errors
  ///
  /// A malformed or oversized chunked framing; the connection cannot continue after it.
  pub fn decode(&mut self, buf: &mut BytesMut) -> Result<Decoded, Error> {
    loop {
      match self.state {
        State::Done => return Ok(Decoded::End),
        State::Length(0) => {
          self.state = State::Done;
          return Ok(Decoded::End);
        }
        State::Length(_) | State::ChunkData(_) if buf.is_empty() => return Ok(Decoded::NeedMore),
        State::Length(left) => {
          let take = take_len(left, buf.len());
          self.state = State::Length(left - take as u64);
          return Ok(Decoded::Data(buf.split_to(take).freeze()));
        }
        State::ChunkData(left) => {
          let take = take_len(left, buf.len());
          let left = left - take as u64;
          self.state = if left == 0 {
            State::ChunkEnd
          } else {
            State::ChunkData(left)
          };
          return Ok(Decoded::Data(buf.split_to(take).freeze()));
        }
        State::ChunkSize => {
          let Some(line) = self.line(buf)? else {
            return Ok(Decoded::NeedMore);
          };
          let size = chunk_size(&line)?;
          self.state = if size == 0 {
            State::Trailers
          } else {
            State::ChunkData(size)
          };
        }
        State::ChunkEnd => {
          if buf.len() < 2 {
            return Ok(Decoded::NeedMore);
          }
          if &buf[..2] != b"\r\n" {
            return Err(Error::Malformed);
          }
          buf.advance(2);
          self.state = State::ChunkSize;
        }
        State::Trailers => return self.trailers(buf),
      }
    }
  }

  /// One CRLF-terminated line, without its terminator; a bare LF is rejected.
  fn line(&self, buf: &mut BytesMut) -> Result<Option<Bytes>, Error> {
    let Some(end) = buf.iter().position(|&byte| byte == b'\n') else {
      return if buf.len() > self.limits.max_chunk_line {
        Err(Error::TooLarge)
      } else {
        Ok(None)
      };
    };
    if end > self.limits.max_chunk_line {
      return Err(Error::TooLarge);
    }
    if end == 0 || buf[end - 1] != b'\r' {
      return Err(Error::Malformed);
    }
    let line = buf.split_to(end + 1).freeze();
    Ok(Some(line.slice(..end - 1)))
  }

  fn trailers(&mut self, buf: &mut BytesMut) -> Result<Decoded, Error> {
    if buf.starts_with(b"\r\n") {
      buf.advance(2);
      self.state = State::Done;
      return Ok(Decoded::End);
    }
    let mut headers = [httparse::EMPTY_HEADER; MAX_TRAILERS];
    let (len, spans) = match httparse::parse_headers(buf, &mut headers) {
      Ok(httparse::Status::Complete((len, fields))) if len <= self.limits.max_trailers_len => {
        let base = buf.as_ptr() as usize;
        let span = |part: &[u8]| (part.as_ptr() as usize - base, part.len());
        let spans = fields
          .iter()
          .map(|field| (span(field.name.as_bytes()), span(field.value)))
          .collect::<Vec<_>>();
        (len, spans)
      }
      Ok(httparse::Status::Partial) if buf.len() <= self.limits.max_trailers_len => {
        return Ok(Decoded::NeedMore);
      }
      Ok(_) | Err(httparse::Error::TooManyHeaders) => return Err(Error::TooLarge),
      Err(_) => return Err(Error::Malformed),
    };
    let block = buf.split_to(len).freeze();
    let slice = |(start, len): (usize, usize)| block.slice(start..start + len);
    let fields = spans
      .into_iter()
      .map(|(name, value)| (slice(name), slice(value)))
      .collect();
    self.state = State::Done;
    Ok(Decoded::Trailers(fields))
  }
}

/// A complete chunked body found in the receive buffer.
struct Whole {
  /// Its length on the wire, last chunk and empty line included.
  encoded: usize,
  /// The data it carries.
  size: usize,
  /// Where the data of its one chunk is, when it has exactly one.
  only: Option<(usize, usize)>,
}

/// The data start and length of the chunk whose size line starts at `at`; `None` when the line
/// is not all there, longer than `max_line` or not valid, which the decoder then reports.
fn next_chunk(buf: &[u8], at: usize, max_line: usize) -> Option<(usize, usize)> {
  let rest = buf.get(at..)?;
  let end = rest.iter().position(|&byte| byte == b'\n')?;
  if end > max_line || end == 0 || rest[end - 1] != b'\r' {
    return None;
  }
  let size = usize::try_from(chunk_size(&rest[..end - 1]).ok()?).ok()?;
  Some((at + end + 1, size))
}

fn take_len(left: u64, available: usize) -> usize {
  usize::try_from(left).map_or(available, |left| left.min(available))
}

fn chunk_size(line: &[u8]) -> Result<u64, Error> {
  let digits = line
    .iter()
    .take_while(|byte| byte.is_ascii_hexdigit())
    .count();
  let rest = &line[digits..];
  // Chunk extensions follow a ';' and are ignored; anything else after the size is not.
  if digits == 0
    || digits > 15
    || !(rest.is_empty() || rest.trim_ascii_start().first() == Some(&b';'))
  {
    return Err(Error::Malformed);
  }
  Ok(line[..digits].iter().fold(0, |size, &digit| {
    let value = match digit {
      b'0'..=b'9' => digit - b'0',
      b'a'..=b'f' => digit - b'a' + 10,
      _ => digit - b'A' + 10,
    };
    size * 16 + u64::from(value)
  }))
}
