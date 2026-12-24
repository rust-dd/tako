use std::fmt;

/// An HTTP/2 error code (RFC 9113, section 7); unknown codes are kept as received.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Reason(pub u32);

impl Reason {
  pub const NO_ERROR: Self = Self(0x0);
  pub const PROTOCOL_ERROR: Self = Self(0x1);
  pub const INTERNAL_ERROR: Self = Self(0x2);
  pub const FLOW_CONTROL_ERROR: Self = Self(0x3);
  pub const SETTINGS_TIMEOUT: Self = Self(0x4);
  pub const STREAM_CLOSED: Self = Self(0x5);
  pub const FRAME_SIZE_ERROR: Self = Self(0x6);
  pub const REFUSED_STREAM: Self = Self(0x7);
  pub const CANCEL: Self = Self(0x8);
  pub const COMPRESSION_ERROR: Self = Self(0x9);
  pub const CONNECT_ERROR: Self = Self(0xa);
  pub const ENHANCE_YOUR_CALM: Self = Self(0xb);
  pub const INADEQUATE_SECURITY: Self = Self(0xc);
  pub const HTTP_1_1_REQUIRED: Self = Self(0xd);

  /// The registered name, or `None` for a code RFC 9113 does not define.
  #[must_use]
  pub const fn name(self) -> Option<&'static str> {
    Some(match self.0 {
      0x0 => "NO_ERROR",
      0x1 => "PROTOCOL_ERROR",
      0x2 => "INTERNAL_ERROR",
      0x3 => "FLOW_CONTROL_ERROR",
      0x4 => "SETTINGS_TIMEOUT",
      0x5 => "STREAM_CLOSED",
      0x6 => "FRAME_SIZE_ERROR",
      0x7 => "REFUSED_STREAM",
      0x8 => "CANCEL",
      0x9 => "COMPRESSION_ERROR",
      0xa => "CONNECT_ERROR",
      0xb => "ENHANCE_YOUR_CALM",
      0xc => "INADEQUATE_SECURITY",
      0xd => "HTTP_1_1_REQUIRED",
      _ => return None,
    })
  }
}

impl fmt::Debug for Reason {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self.name() {
      Some(name) => f.write_str(name),
      None => write!(f, "Reason({:#x})", self.0),
    }
  }
}

impl fmt::Display for Reason {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Debug::fmt(self, f)
  }
}
