//! The boundary in a form's `Content-Type`, and the headers of its parts.

use std::borrow::Cow;
use std::sync::OnceLock;

use bytes::Buf;
use bytes::Bytes;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use memchr::memmem;

use super::MultipartError;

const MAX_HEADERS: usize = 32;

/// What separates the parts of a `multipart/form-data` body: `\r\n--` and the boundary.
pub(super) fn delimiter(content_type: &str) -> Result<memmem::Finder<'static>, &'static str> {
  let essence = content_type.split(';').next().unwrap_or_default();
  if !essence.trim().eq_ignore_ascii_case("multipart/form-data") {
    return Err("Content-Type is not multipart/form-data");
  }
  let boundary = parameter(content_type, "boundary").filter(|boundary| !boundary.is_empty());
  let boundary = boundary.ok_or("multipart boundary not found in Content-Type")?;
  Ok(memmem::Finder::new(&["\r\n--", &boundary].concat()).into_owned())
}

/// The value of a `; name=value` parameter. In a quoted one, `\"` is a quote and any other
/// backslash stands for itself, as in the paths that some clients send.
fn parameter<'h>(header: &'h str, name: &str) -> Option<Cow<'h, str>> {
  let mut rest = &header[header.find(';')?..];
  loop {
    rest = rest.trim_start_matches(|c: char| c == ';' || c.is_ascii_whitespace());
    let end = rest.find(['=', ';'])?;
    let key = rest[..end].trim_ascii_end();
    let Some(value) = rest[end..].strip_prefix('=') else {
      rest = &rest[end..];
      continue;
    };
    let value = value.trim_ascii_start();
    let (value, after) = if let Some(quoted) = value.strip_prefix('"') {
      let end = closing_quote(quoted)?;
      (unescaped(&quoted[..end]), &quoted[end + 1..])
    } else {
      let end = value.find(';').unwrap_or(value.len());
      (Cow::Borrowed(value[..end].trim_ascii_end()), &value[end..])
    };
    if key.eq_ignore_ascii_case(name) {
      return Some(value);
    }
    rest = after;
  }
}

fn closing_quote(quoted: &str) -> Option<usize> {
  let mut quotes = quoted.match_indices('"').map(|(at, _)| at);
  quotes.find(|&at| !quoted[..at].ends_with('\\'))
}

fn unescaped(quoted: &str) -> Cow<'_, str> {
  if quoted.contains("\\\"") {
    Cow::Owned(quoted.replace("\\\"", "\""))
  } else {
    Cow::Borrowed(quoted)
  }
}

/// What the headers of one part say.
#[derive(Debug)]
pub(super) struct Head {
  pub(super) name: Option<String>,
  pub(super) file_name: Option<String>,
  pub(super) content_type: Option<String>,
  /// The header lines, checked, with the empty line that ends them.
  lines: Bytes,
  headers: OnceLock<HeaderMap>,
}

impl Head {
  /// Takes the rest of a boundary's line and the header lines up to the empty one off `data`,
  /// or nothing if they are not whole yet.
  pub(super) fn parse(data: &mut Bytes) -> Result<Option<Self>, MultipartError> {
    let padding = (data.iter())
      .take_while(|byte| matches!(byte, b' ' | b'\t'))
      .count();
    let Some(start) = data[padding..].first_chunk::<2>() else {
      return Ok(None);
    };
    if start != b"\r\n" {
      return Err(MultipartError::Malformed("text after a boundary"));
    }
    let start = padding + 2;
    let mut slots = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let Some((len, lines)) = parse_lines(&data[start..], &mut slots)? else {
      return Ok(None);
    };
    // `httparse` takes a bare line feed too, which must not end the headers here.
    if !data[..start + len].ends_with(b"\r\n\r\n") {
      return Err(MultipartError::Malformed("invalid part headers"));
    }

    let mut head = Self {
      name: None,
      file_name: None,
      content_type: None,
      lines: Bytes::new(),
      headers: OnceLock::new(),
    };
    for header in lines {
      if header.name.eq_ignore_ascii_case("content-disposition") {
        let value = String::from_utf8_lossy(header.value);
        head.name = parameter(&value, "name").map(Cow::into_owned);
        head.file_name = parameter(&value, "filename").map(Cow::into_owned);
      } else if header.name.eq_ignore_ascii_case("content-type") {
        head.content_type = Some(String::from_utf8_lossy(header.value).into_owned());
      }
    }
    head.lines = data.split_to(start + len);
    head.lines.advance(start);
    Ok(Some(head))
  }

  /// Built on the first call, as most handlers need only what the fields above hold.
  pub(super) fn headers(&self) -> &HeaderMap {
    self.headers.get_or_init(|| {
      let mut slots = [httparse::EMPTY_HEADER; MAX_HEADERS];
      let lines = parse_lines(&self.lines, &mut slots);
      let lines = lines.ok().flatten().map_or(&[][..], |(_, lines)| lines);
      let mut headers = HeaderMap::with_capacity(lines.len());
      for header in lines {
        if let (Ok(name), Ok(value)) = (
          HeaderName::from_bytes(header.name.as_bytes()),
          HeaderValue::from_bytes(header.value),
        ) {
          headers.insert(name, value);
        }
      }
      headers
    })
  }
}

type Lines<'s, 'l> = Option<(usize, &'s [httparse::Header<'l>])>;

fn parse_lines<'s, 'l>(
  lines: &'l [u8],
  slots: &'s mut [httparse::Header<'l>],
) -> Result<Lines<'s, 'l>, MultipartError> {
  match httparse::parse_headers(lines, slots) {
    Ok(httparse::Status::Complete(whole)) => Ok(Some(whole)),
    Ok(httparse::Status::Partial) => Ok(None),
    Err(_) => Err(MultipartError::Malformed("invalid part headers")),
  }
}
