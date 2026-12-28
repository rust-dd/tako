use std::fs::Metadata;
use std::time::SystemTime;

/// What a `stat` says about a file; a change means that what was read of it is stale.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
  pub(crate) len: u64,
  pub(crate) modified: Option<SystemTime>,
  #[cfg(unix)]
  id: (u64, u64),
}

impl Stamp {
  pub(crate) fn of(metadata: &Metadata) -> Self {
    Self {
      len: metadata.len(),
      modified: metadata.modified().ok(),
      #[cfg(unix)]
      id: id(metadata),
    }
  }

  #[cfg(feature = "compio")]
  pub(super) fn of_compio(metadata: &compio::fs::Metadata) -> Self {
    Self {
      len: metadata.len(),
      modified: metadata.modified().ok(),
      #[cfg(unix)]
      id: id(metadata),
    }
  }

  /// Whether both name one file, which may have been written to in between.
  pub(crate) fn same_file(&self, other: &Self) -> bool {
    #[cfg(unix)]
    return self.id == other.id;
    #[cfg(not(unix))]
    return self == other;
  }
}

#[cfg(unix)]
fn id(metadata: &impl std::os::unix::fs::MetadataExt) -> (u64, u64) {
  (metadata.dev(), metadata.ino())
}
