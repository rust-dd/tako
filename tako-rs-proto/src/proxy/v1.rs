//! PROXY protocol v1 (text format) parsing.

use std::net::IpAddr;
use std::net::SocketAddr;

use super::Error;
use super::Parsed;
use super::header::ProxyFields;
use super::header::ProxyTransport;
use super::header::ProxyVersion;

const PREFIX: &[u8] = b"PROXY ";

/// The shortest valid line, `PROXY UNKNOWN\r\n`.
pub(super) const MIN_LEN: usize = 15;

/// Longest v1 header line the specification allows, CRLF included.
const MAX_LEN: usize = 107;

/// Address fields a `TCP4` or `TCP6` line carries after its protocol.
const ADDRESS_FIELDS: usize = 4;

const CRLF_LEN: usize = 2;

pub(super) fn parse(buf: &[u8]) -> Parsed {
  let prefix = buf.len().min(PREFIX.len());
  if buf[..prefix] != PREFIX[..prefix] {
    return Parsed::Invalid(Error::Signature);
  }
  let window = &buf[..buf.len().min(MAX_LEN)];
  if let Some(end) = window.windows(2).position(|pair| pair == b"\r\n") {
    return match parse_line(&buf[..end]) {
      Ok(header) => Parsed::Header(header.into(), end + CRLF_LEN),
      Err(err) => Parsed::Invalid(err),
    };
  }
  if buf.len() >= MAX_LEN {
    return Parsed::Invalid(Error::V1TooLong);
  }
  match needed(buf) {
    Ok(needed) => Parsed::Incomplete {
      needed: needed.min(MAX_LEN - buf.len()),
    },
    Err(err) => Parsed::Invalid(err),
  }
}

/// The fewest bytes any valid line starting with `buf` still lacks, so reading that many never
/// runs past the CRLF; `buf` holds no CRLF yet.
fn needed(buf: &[u8]) -> Result<usize, Error> {
  match buf.strip_suffix(b"\r") {
    Some(body) => lacking(body).map(|_| 1),
    None => lacking(buf),
  }
}

/// [`needed`] for a prefix that does not end in the CR that may start the CRLF.
fn lacking(buf: &[u8]) -> Result<usize, Error> {
  let Some(rest) = buf.get(PREFIX.len()..) else {
    return Ok(MIN_LEN - buf.len());
  };
  let mut fields = rest.split(|&byte| byte == b' ');
  let protocol = fields.next().unwrap_or_default();
  let Some(first) = fields.next() else {
    let finish = |name: &[u8], tail: usize| {
      name
        .starts_with(protocol)
        .then(|| name.len() - protocol.len() + tail)
    };
    // Each address field is a space and at least one byte.
    let tcp = 2 * ADDRESS_FIELDS + CRLF_LEN;
    return [
      finish(b"UNKNOWN", CRLF_LEN),
      finish(b"TCP4", tcp),
      finish(b"TCP6", tcp),
    ]
    .into_iter()
    .flatten()
    .min()
    .ok_or(Error::V1Protocol);
  };
  match protocol {
    b"UNKNOWN" => Ok(CRLF_LEN),
    b"TCP4" | b"TCP6" => {
      let (index, current) = fields.fold((1, first), |(index, _), field| (index + 1, field));
      let missing = ADDRESS_FIELDS.saturating_sub(index);
      let unstarted = usize::from(current.is_empty() && index <= ADDRESS_FIELDS);
      Ok(unstarted + 2 * missing + CRLF_LEN)
    }
    _ => Err(Error::V1Protocol),
  }
}

/// Parses `PROXY TCP4|TCP6|UNKNOWN <src> <dst> <srcport> <dstport>` without its CRLF.
fn parse_line(line: &[u8]) -> Result<ProxyFields, Error> {
  let text = std::str::from_utf8(line).map_err(|_| Error::V1Utf8)?;
  let mut parts = text.split(' ').skip(1);
  match parts.next() {
    Some("UNKNOWN") => Ok(ProxyFields::empty(
      ProxyVersion::V1,
      ProxyTransport::Unknown,
    )),
    Some("TCP4" | "TCP6") => {
      let (Some(src_ip), Some(dst_ip), Some(src_port), Some(dst_port)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
      else {
        return Err(Error::V1Fields);
      };
      let src_ip = src_ip.parse::<IpAddr>().map_err(|_| Error::V1Address)?;
      let dst_ip = dst_ip.parse::<IpAddr>().map_err(|_| Error::V1Address)?;
      let src_port = src_port.parse::<u16>().map_err(|_| Error::V1Port)?;
      let dst_port = dst_port.parse::<u16>().map_err(|_| Error::V1Port)?;

      let mut header = ProxyFields::empty(ProxyVersion::V1, ProxyTransport::Tcp);
      header.source = Some(SocketAddr::new(src_ip, src_port));
      header.destination = Some(SocketAddr::new(dst_ip, dst_port));
      Ok(header)
    }
    _ => Err(Error::V1Protocol),
  }
}
