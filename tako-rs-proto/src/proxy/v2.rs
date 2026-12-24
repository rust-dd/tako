//! PROXY protocol v2 (binary format) parsing, including CRC32C verification.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;

use super::Error;
use super::Parsed;
use super::crc32c;
use super::header::MAX_PROXY_ADDR_LEN;
use super::header::PP2_TYPE_CRC32C;
use super::header::ProxyHeader;
use super::header::ProxyTransport;
use super::header::ProxyVersion;
use super::header::apply_tlvs;

/// PROXY protocol v2 binary signature (12 bytes).
pub(super) const SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";

/// Signature, version and command, family and protocol, and the address block length.
const FIXED_LEN: usize = 16;

pub(super) fn parse(buf: &[u8]) -> Parsed {
  let signature = buf.len().min(SIGNATURE.len());
  if buf[..signature] != SIGNATURE[..signature] {
    return Parsed::Invalid(Error::Signature);
  }
  let Some(fixed) = buf.first_chunk::<FIXED_LEN>() else {
    return Parsed::Incomplete {
      needed: FIXED_LEN - buf.len(),
    };
  };
  let total = match address_len(fixed) {
    Ok(len) => FIXED_LEN + len,
    Err(err) => return Parsed::Invalid(err),
  };
  match buf.get(..total).map(parse_v2) {
    Some(Ok(header)) => Parsed::Header(header, total),
    Some(Err(err)) => Parsed::Invalid(err),
    None => Parsed::Incomplete {
      needed: total - buf.len(),
    },
  }
}

/// Offset of the first `PP2_TYPE_CRC32C` value within the TLV section, and that value.
fn locate_crc32c_tlv(mut buf: &[u8]) -> Option<(usize, &[u8])> {
  let mut offset = 0usize;
  while buf.len() >= 3 {
    let kind = buf[0];
    let len = u16::from_be_bytes([buf[1], buf[2]]) as usize;
    let value = buf.get(3..3 + len)?;
    if kind == PP2_TYPE_CRC32C {
      return Some((offset + 3, value));
    }
    buf = &buf[3 + len..];
    offset += 3 + len;
  }
  None
}

/// Checks the CRC32C TLV against the whole header with its own value zeroed, as the spec
/// computes it; `None` without such a TLV, `Some(false)` for one that is not 4 bytes.
fn verify_v2_crc32c(bytes: &[u8], tlv_start: usize) -> Option<bool> {
  let (value_offset_in_tlvs, value) = locate_crc32c_tlv(bytes.get(tlv_start..)?)?;
  let Ok(expected) = <[u8; 4]>::try_from(value) else {
    return Some(false);
  };
  let zero_at = tlv_start + value_offset_in_tlvs;
  let computed = crc32c::checksum([&bytes[..zero_at], &[0; 4], &bytes[zero_at + 4..]]);
  Some(computed == u32::from_be_bytes(expected))
}

/// Validates the 4 bytes after the signature and returns the length of the address block that
/// follows them.
fn address_len(fixed: &[u8; FIXED_LEN]) -> Result<usize, Error> {
  let hdr = &fixed[SIGNATURE.len()..];
  let version = (hdr[0] >> 4) & 0x0F;
  if version != 2 {
    return Err(Error::V2Version(version));
  }

  let addr_len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
  if addr_len > MAX_PROXY_ADDR_LEN {
    return Err(Error::V2TooLong(addr_len));
  }
  let command = hdr[0] & 0x0F;
  if command > 1 {
    return Err(Error::V2Command(command));
  }
  if command == 0 {
    return Ok(addr_len);
  }
  let family = hdr[1] >> 4;
  let protocol = hdr[1] & 0x0F;
  if family > 3 || protocol > 2 {
    return Err(Error::V2Family(hdr[1]));
  }
  let required = match (family, protocol) {
    (0, _) | (_, 0) => 0,
    (1, _) => 12,
    (2, _) => 36,
    (3, _) => 216,
    _ => unreachable!("family was validated"),
  };
  if addr_len < required {
    return Err(Error::V2Truncated {
      len: addr_len,
      required,
    });
  }
  Ok(addr_len)
}

/// Parses a v2 header whose fixed part [`address_len`] validated, address block included.
fn parse_v2(bytes: &[u8]) -> Result<ProxyHeader, Error> {
  let hdr = &bytes[SIGNATURE.len()..FIXED_LEN];
  let addr_buf = &bytes[FIXED_LEN..];
  let command = hdr[0] & 0x0F;
  let family = (hdr[1] >> 4) & 0x0F;
  let protocol = hdr[1] & 0x0F;

  // LOCAL ignores the protocol block, including its optional metadata.
  if command == 0 {
    return Ok(ProxyHeader::empty(
      ProxyVersion::V2,
      ProxyTransport::Unknown,
    ));
  }

  let transport = match (family, protocol) {
    (1..=3, 1) => ProxyTransport::Tcp,
    (1..=3, 2) => ProxyTransport::Udp,
    _ => ProxyTransport::Unknown,
  };

  let mut header = ProxyHeader::empty(ProxyVersion::V2, transport);

  let consumed: usize = match (family, protocol) {
    // UNSPEC has no forwarded address block; optional TLVs start at offset zero.
    (0, _) | (_, 0) => 0,
    // AF_INET (IPv4)
    (1, _) if addr_buf.len() >= 12 => {
      let src_ip = Ipv4Addr::new(addr_buf[0], addr_buf[1], addr_buf[2], addr_buf[3]);
      let dst_ip = Ipv4Addr::new(addr_buf[4], addr_buf[5], addr_buf[6], addr_buf[7]);
      let src_port = u16::from_be_bytes([addr_buf[8], addr_buf[9]]);
      let dst_port = u16::from_be_bytes([addr_buf[10], addr_buf[11]]);
      header.source = Some(SocketAddr::new(IpAddr::V4(src_ip), src_port));
      header.destination = Some(SocketAddr::new(IpAddr::V4(dst_ip), dst_port));
      12
    }
    // AF_INET6 (IPv6)
    (2, _) if addr_buf.len() >= 36 => {
      let src_ip = Ipv6Addr::from(<[u8; 16]>::try_from(&addr_buf[0..16]).unwrap());
      let dst_ip = Ipv6Addr::from(<[u8; 16]>::try_from(&addr_buf[16..32]).unwrap());
      let src_port = u16::from_be_bytes([addr_buf[32], addr_buf[33]]);
      let dst_port = u16::from_be_bytes([addr_buf[34], addr_buf[35]]);
      header.source = Some(SocketAddr::new(IpAddr::V6(src_ip), src_port));
      header.destination = Some(SocketAddr::new(IpAddr::V6(dst_ip), dst_port));
      36
    }
    // AF_UNIX — 108-byte src + 108-byte dst NUL-terminated paths.
    (3, _) if addr_buf.len() >= 216 => {
      let src = parse_unix_path(&addr_buf[0..108]);
      let dst = parse_unix_path(&addr_buf[108..216]);
      header.source_unix = src;
      header.destination_unix = dst;
      216
    }
    _ => 0,
  };

  header.crc32c_verified = match verify_v2_crc32c(bytes, FIXED_LEN + consumed) {
    Some(false) => return Err(Error::V2Checksum),
    verified => verified.is_some(),
  };

  if consumed < addr_buf.len() {
    apply_tlvs(&mut header, &addr_buf[consumed..]);
  }

  Ok(header)
}

/// Decodes a NUL-terminated `AF_UNIX` path; `None` when it is empty.
fn parse_unix_path(bytes: &[u8]) -> Option<std::path::PathBuf> {
  let nul = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
  if nul == 0 {
    return None;
  }
  std::str::from_utf8(&bytes[..nul])
    .ok()
    .map(|s| std::path::PathBuf::from(s.to_string()))
}
