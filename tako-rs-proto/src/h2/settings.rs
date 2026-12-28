use super::Reason;

pub(crate) const MIN_MAX_FRAME_SIZE: u32 = 16_384;
pub(crate) const MAX_MAX_FRAME_SIZE: u32 = (1 << 24) - 1;
pub(crate) const MAX_WINDOW_SIZE: u32 = (1 << 31) - 1;

pub(crate) const HEADER_TABLE_SIZE: u16 = 0x1;
pub(crate) const ENABLE_PUSH: u16 = 0x2;
pub(crate) const MAX_CONCURRENT_STREAMS: u16 = 0x3;
pub(crate) const INITIAL_WINDOW_SIZE: u16 = 0x4;
pub(crate) const MAX_FRAME_SIZE: u16 = 0x5;
pub(crate) const MAX_HEADER_LIST_SIZE: u16 = 0x6;
pub(crate) const ENABLE_CONNECT_PROTOCOL: u16 = 0x8;

/// SETTINGS parameters (RFC 9113, section 6.5.2), starting from the protocol defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
  pub header_table_size: u32,
  pub enable_push: bool,
  pub max_concurrent_streams: Option<u32>,
  pub initial_window_size: u32,
  pub max_frame_size: u32,
  pub max_header_list_size: Option<u32>,
  pub enable_connect_protocol: bool,
}

impl Default for Settings {
  fn default() -> Self {
    Self {
      header_table_size: 4096,
      enable_push: true,
      max_concurrent_streams: None,
      initial_window_size: 65_535,
      max_frame_size: MIN_MAX_FRAME_SIZE,
      max_header_list_size: None,
      enable_connect_protocol: false,
    }
  }
}

impl Settings {
  /// Applies one received parameter; unknown identifiers are ignored, as RFC 9113 requires.
  ///
  /// # Errors
  ///
  /// The connection error a value outside its allowed range calls for.
  pub fn apply(&mut self, id: u16, value: u32) -> Result<(), Reason> {
    match id {
      HEADER_TABLE_SIZE => self.header_table_size = value,
      ENABLE_PUSH => self.enable_push = flag(value)?,
      MAX_CONCURRENT_STREAMS => self.max_concurrent_streams = Some(value),
      INITIAL_WINDOW_SIZE if value > MAX_WINDOW_SIZE => return Err(Reason::FLOW_CONTROL_ERROR),
      INITIAL_WINDOW_SIZE => self.initial_window_size = value,
      MAX_FRAME_SIZE if !(MIN_MAX_FRAME_SIZE..=MAX_MAX_FRAME_SIZE).contains(&value) => {
        return Err(Reason::PROTOCOL_ERROR);
      }
      MAX_FRAME_SIZE => self.max_frame_size = value,
      MAX_HEADER_LIST_SIZE => self.max_header_list_size = Some(value),
      ENABLE_CONNECT_PROTOCOL => self.enable_connect_protocol = flag(value)?,
      _ => {}
    }
    Ok(())
  }

  /// The parameters that differ from the protocol defaults, as a SETTINGS frame carries them.
  #[must_use]
  pub fn changed(&self) -> Vec<(u16, u32)> {
    let default = Self::default();
    let mut params = Vec::with_capacity(7);
    let mut push = |changed: bool, id: u16, value: u32| {
      if changed {
        params.push((id, value));
      }
    };
    push(
      self.header_table_size != default.header_table_size,
      HEADER_TABLE_SIZE,
      self.header_table_size,
    );
    push(
      self.enable_push != default.enable_push,
      ENABLE_PUSH,
      u32::from(self.enable_push),
    );
    if let Some(max) = self.max_concurrent_streams {
      push(true, MAX_CONCURRENT_STREAMS, max);
    }
    push(
      self.initial_window_size != default.initial_window_size,
      INITIAL_WINDOW_SIZE,
      self.initial_window_size,
    );
    push(
      self.max_frame_size != default.max_frame_size,
      MAX_FRAME_SIZE,
      self.max_frame_size,
    );
    if let Some(max) = self.max_header_list_size {
      push(true, MAX_HEADER_LIST_SIZE, max);
    }
    push(self.enable_connect_protocol, ENABLE_CONNECT_PROTOCOL, 1);
    params
  }
}

fn flag(value: u32) -> Result<bool, Reason> {
  match value {
    0 => Ok(false),
    1 => Ok(true),
    _ => Err(Reason::PROTOCOL_ERROR),
  }
}
