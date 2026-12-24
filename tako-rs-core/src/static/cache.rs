use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use bytes::Bytes;

use crate::file_io::response::FileMeta;

/// Larger files are always streamed from disk.
pub(crate) const MAX_CACHED_FILE: u64 = 1024 * 1024;

/// Encodings in slot order: the original first, then its sidecars.
pub(crate) const ENCODINGS: [Option<&str>; 3] = [None, Some("br"), Some("gzip")];

/// Request paths resolved to their files, small ones kept in memory.
pub(crate) struct FileCache {
  entries: scc::HashMap<Box<str>, Arc<Entry>>,
  capacity: u64,
  used: AtomicU64,
}

/// One request path: the file it resolved to and the sidecars found next to it.
pub(crate) struct Entry {
  pub(crate) original: PathBuf,
  pub(crate) slots: [Slot; 3],
}

pub(crate) enum Slot {
  Missing,
  Disk(PathBuf),
  Memory(Box<Variant>),
}

pub(crate) struct Variant {
  path: PathBuf,
  stamp: Stamp,
  pub(crate) bytes: Bytes,
  pub(crate) meta: FileMeta,
}

/// What a `stat` says about a file; a change means the cached copy is stale.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
  len: u64,
  modified: Option<SystemTime>,
  #[cfg(unix)]
  inode: u64,
}

impl Stamp {
  fn of(metadata: &std::fs::Metadata) -> Self {
    Self {
      len: metadata.len(),
      modified: metadata.modified().ok(),
      #[cfg(unix)]
      inode: std::os::unix::fs::MetadataExt::ino(metadata),
    }
  }
}

impl Variant {
  /// One `stat` of the path: the disk is the source of truth.
  pub(crate) fn is_fresh(&self) -> bool {
    std::fs::metadata(&self.path).is_ok_and(|metadata| Stamp::of(&metadata) == self.stamp)
  }
}

impl Entry {
  /// Reads every variant of `original` that is enabled and present, keeping those of at most
  /// `read_limit` bytes in memory.
  pub(crate) fn load(original: PathBuf, sidecars: [Option<PathBuf>; 2], read_limit: u64) -> Self {
    let [br, gzip] = sidecars;
    let mut paths = [Some(original.clone()), br, gzip];
    let slots = std::array::from_fn(|index| match paths[index].take() {
      None => Slot::Missing,
      Some(path) => match read_small(&path, &original, ENCODINGS[index], read_limit) {
        Ok(Some(variant)) => Slot::Memory(Box::new(variant)),
        Ok(None) => Slot::Disk(path),
        Err(_) => Slot::Missing,
      },
    });
    Self { original, slots }
  }

  /// The slot to answer with: the most preferred sidecar present, else the original.
  pub(crate) fn pick(&self, preferred: &[(&str, f32); 2]) -> (&Slot, Option<&'static str>) {
    preferred
      .iter()
      .filter(|(_, quality)| *quality > 0.0)
      .find_map(|(name, _)| {
        let index = ENCODINGS
          .iter()
          .position(|encoding| *encoding == Some(*name))?;
        match &self.slots[index] {
          Slot::Missing => None,
          slot => Some((slot, ENCODINGS[index])),
        }
      })
      .unwrap_or((&self.slots[0], None))
  }

  fn memory(&self) -> u64 {
    self
      .slots
      .iter()
      .map(|slot| match slot {
        Slot::Memory(variant) => variant.bytes.len() as u64,
        _ => 0,
      })
      .sum()
  }
}

fn read_small(
  path: &Path,
  original: &Path,
  encoding: Option<&str>,
  read_limit: u64,
) -> io::Result<Option<Variant>> {
  let file = std::fs::File::open(path)?;
  let metadata = file.metadata()?;
  if !metadata.is_file() {
    return Err(io::Error::new(
      io::ErrorKind::InvalidInput,
      "not a regular file",
    ));
  }
  if metadata.len() > read_limit {
    return Ok(None);
  }
  let mut contents = Vec::with_capacity(metadata.len() as usize);
  file.take(metadata.len()).read_to_end(&mut contents)?;
  let meta = FileMeta::new(
    contents.len() as u64,
    metadata.modified().ok(),
    original,
    encoding,
  );
  Ok(Some(Variant {
    path: path.to_owned(),
    stamp: Stamp::of(&metadata),
    bytes: Bytes::from(contents),
    meta,
  }))
}

impl FileCache {
  pub(crate) fn new(capacity: u64) -> Self {
    Self {
      entries: scc::HashMap::default(),
      capacity,
      used: AtomicU64::new(0),
    }
  }

  /// Largest file worth reading into memory.
  pub(crate) fn read_limit(&self) -> u64 {
    MAX_CACHED_FILE.min(self.capacity)
  }

  pub(crate) fn get(&self, key: &str) -> Option<Arc<Entry>> {
    self.entries.read_sync(key, |_, entry| Arc::clone(entry))
  }

  /// Keeps `entry` when it fits the capacity; either way it is returned for this request.
  pub(crate) fn insert(&self, key: &str, entry: Entry) -> Arc<Entry> {
    let entry = Arc::new(entry);
    let size = entry.memory();
    let mut used = self.used.load(Ordering::Relaxed);
    let reserved = loop {
      let Some(total) = used
        .checked_add(size)
        .filter(|total| *total <= self.capacity)
      else {
        break false;
      };
      match self
        .used
        .compare_exchange_weak(used, total, Ordering::Relaxed, Ordering::Relaxed)
      {
        Ok(_) => break true,
        Err(actual) => used = actual,
      }
    };
    if reserved && let Some(old) = self.entries.upsert_sync(key.into(), Arc::clone(&entry)) {
      self.used.fetch_sub(old.memory(), Ordering::Relaxed);
    }
    entry
  }

  pub(crate) fn remove(&self, key: &str) {
    if let Some((_, old)) = self.entries.remove_sync(key) {
      self.used.fetch_sub(old.memory(), Ordering::Relaxed);
    }
  }
}
