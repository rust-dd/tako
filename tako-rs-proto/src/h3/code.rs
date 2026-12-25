use std::fmt;

/// An HTTP/3 or QPACK error code (RFC 9114, section 8.1; RFC 9204, section 6); unknown codes
/// are kept as received.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Code(pub u64);

impl Code {
  pub const H3_NO_ERROR: Self = Self(0x100);
  pub const H3_GENERAL_PROTOCOL_ERROR: Self = Self(0x101);
  pub const H3_INTERNAL_ERROR: Self = Self(0x102);
  pub const H3_STREAM_CREATION_ERROR: Self = Self(0x103);
  pub const H3_CLOSED_CRITICAL_STREAM: Self = Self(0x104);
  pub const H3_FRAME_UNEXPECTED: Self = Self(0x105);
  pub const H3_FRAME_ERROR: Self = Self(0x106);
  pub const H3_EXCESSIVE_LOAD: Self = Self(0x107);
  pub const H3_ID_ERROR: Self = Self(0x108);
  pub const H3_SETTINGS_ERROR: Self = Self(0x109);
  pub const H3_MISSING_SETTINGS: Self = Self(0x10a);
  pub const H3_REQUEST_REJECTED: Self = Self(0x10b);
  pub const H3_REQUEST_CANCELLED: Self = Self(0x10c);
  pub const H3_REQUEST_INCOMPLETE: Self = Self(0x10d);
  pub const H3_MESSAGE_ERROR: Self = Self(0x10e);
  pub const H3_CONNECT_ERROR: Self = Self(0x10f);
  pub const H3_VERSION_FALLBACK: Self = Self(0x110);
  pub const QPACK_DECOMPRESSION_FAILED: Self = Self(0x200);
  pub const QPACK_ENCODER_STREAM_ERROR: Self = Self(0x201);
  pub const QPACK_DECODER_STREAM_ERROR: Self = Self(0x202);
  /// RFC 9297, section 2.1.
  pub const H3_DATAGRAM_ERROR: Self = Self(0x33);

  /// The registered name, or `None` for a code these RFCs do not define.
  #[must_use]
  pub const fn name(self) -> Option<&'static str> {
    Some(match self.0 {
      0x100 => "H3_NO_ERROR",
      0x101 => "H3_GENERAL_PROTOCOL_ERROR",
      0x102 => "H3_INTERNAL_ERROR",
      0x103 => "H3_STREAM_CREATION_ERROR",
      0x104 => "H3_CLOSED_CRITICAL_STREAM",
      0x105 => "H3_FRAME_UNEXPECTED",
      0x106 => "H3_FRAME_ERROR",
      0x107 => "H3_EXCESSIVE_LOAD",
      0x108 => "H3_ID_ERROR",
      0x109 => "H3_SETTINGS_ERROR",
      0x10a => "H3_MISSING_SETTINGS",
      0x10b => "H3_REQUEST_REJECTED",
      0x10c => "H3_REQUEST_CANCELLED",
      0x10d => "H3_REQUEST_INCOMPLETE",
      0x10e => "H3_MESSAGE_ERROR",
      0x10f => "H3_CONNECT_ERROR",
      0x110 => "H3_VERSION_FALLBACK",
      0x200 => "QPACK_DECOMPRESSION_FAILED",
      0x201 => "QPACK_ENCODER_STREAM_ERROR",
      0x202 => "QPACK_DECODER_STREAM_ERROR",
      0x33 => "H3_DATAGRAM_ERROR",
      _ => return None,
    })
  }
}

impl fmt::Debug for Code {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self.name() {
      Some(name) => f.write_str(name),
      None => write!(f, "Code({:#x})", self.0),
    }
  }
}

impl fmt::Display for Code {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Debug::fmt(self, f)
  }
}
