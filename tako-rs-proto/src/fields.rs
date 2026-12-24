//! Decoded fields and the request rules HTTP/2 and HTTP/3 share (RFC 9113, section 8; RFC 9114,
//! section 4).

use bytes::Bytes;

/// A decoded header field; `sensitive` marks a never-indexed literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
  pub name: Bytes,
  pub value: Bytes,
  pub sensitive: bool,
}

/// The pseudo-header fields and regular fields of one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
  pub method: Bytes,
  pub scheme: Option<Bytes>,
  pub authority: Option<Bytes>,
  pub path: Option<Bytes>,
  /// Set by an extended CONNECT (RFC 8441, RFC 9220).
  pub protocol: Option<Bytes>,
  pub fields: Vec<Field>,
}

/// A request is malformed: HTTP/2 resets the stream with `PROTOCOL_ERROR`, HTTP/3 with
/// `H3_MESSAGE_ERROR`.
#[derive(Debug)]
pub(crate) struct Malformed;

const CONNECTION_SPECIFIC: [&[u8]; 5] = [
  b"connection",
  b"keep-alive",
  b"proxy-connection",
  b"transfer-encoding",
  b"upgrade",
];

pub(crate) fn request(
  mut fields: Vec<Field>,
  extended_connect: bool,
) -> Result<(RequestHead, Option<u64>), Malformed> {
  let mut head = RequestHead {
    method: Bytes::new(),
    scheme: None,
    authority: None,
    path: None,
    protocol: None,
    fields: Vec::new(),
  };
  let mut method = None;
  let mut content_length = None;
  // Pseudo-header fields must come first (section 8.3), so they are a prefix of `fields`.
  let pseudo = fields
    .iter()
    .take_while(|field| field.name.first() == Some(&b':'))
    .count();
  for field in &mut fields[..pseudo] {
    check_value(&field.value)?;
    let slot = match &field.name[..] {
      b":method" => &mut method,
      b":scheme" => &mut head.scheme,
      b":authority" => &mut head.authority,
      b":path" => &mut head.path,
      b":protocol" => &mut head.protocol,
      _ => return Err(Malformed),
    };
    if slot.replace(std::mem::take(&mut field.value)).is_some() {
      return Err(Malformed);
    }
  }
  for field in &fields[pseudo..] {
    check_regular(field)?;
    if &field.name[..] == b"content-length" {
      let value = parse_length(&field.value)?;
      if content_length
        .replace(value)
        .is_some_and(|seen| seen != value)
      {
        return Err(Malformed);
      }
    }
  }
  fields.drain(..pseudo);
  head.fields = fields;
  head.method = method.ok_or(Malformed)?;
  let connect = &head.method[..] == b"CONNECT";
  match (&head.protocol, connect) {
    (Some(_), true) if extended_connect => require_target(&head)?,
    (Some(_), _) => return Err(Malformed),
    (None, true) => {
      if head.scheme.is_some() || head.path.is_some() || head.authority.is_none() {
        return Err(Malformed);
      }
    }
    (None, false) => require_target(&head)?,
  }
  Ok((head, content_length))
}

/// Trailers carry regular fields only.
pub(crate) fn trailers(fields: &[Field]) -> Result<(), Malformed> {
  fields.iter().try_for_each(check_regular)
}

fn require_target(head: &RequestHead) -> Result<(), Malformed> {
  let (Some(scheme), Some(path)) = (&head.scheme, &head.path) else {
    return Err(Malformed);
  };
  let http = &scheme[..] == b"http" || &scheme[..] == b"https";
  let valid = match path.first() {
    None => false,
    Some(b'/') => true,
    Some(b'*') => path.len() == 1 && &head.method[..] == b"OPTIONS",
    Some(_) => !http,
  };
  if valid { Ok(()) } else { Err(Malformed) }
}

fn check_regular(field: &Field) -> Result<(), Malformed> {
  let name = &field.name[..];
  if name.is_empty()
    || name
      .iter()
      .any(|&b| b <= 0x20 || b.is_ascii_uppercase() || b >= 0x7f || b == b':')
    || CONNECTION_SPECIFIC.contains(&name)
    || (name == b"te" && &field.value[..] != b"trailers")
  {
    return Err(Malformed);
  }
  check_value(&field.value)
}

/// Both RFCs forbid NUL, CR and LF in a value; RFC 9110's field-vchar rules out every other
/// control byte but HTAB, and DEL, so a value that passes needs no second check upstream.
fn check_value(value: &[u8]) -> Result<(), Malformed> {
  let edge = |b: Option<&u8>| matches!(b, Some(b' ' | b'\t'));
  if value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
    || edge(value.first())
    || edge(value.last())
  {
    return Err(Malformed);
  }
  Ok(())
}

fn parse_length(value: &[u8]) -> Result<u64, Malformed> {
  let mut seen = None;
  for part in value.split(|&b| b == b',') {
    let part = part.trim_ascii();
    if part.is_empty() || part.len() > 19 || !part.iter().all(u8::is_ascii_digit) {
      return Err(Malformed);
    }
    let parsed = part.iter().fold(0u64, |n, &d| n * 10 + u64::from(d - b'0'));
    if seen.replace(parsed).is_some_and(|prev| prev != parsed) {
      return Err(Malformed);
    }
  }
  seen.ok_or(Malformed)
}
