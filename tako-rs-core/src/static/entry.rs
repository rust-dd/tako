use std::fs::File;
use std::fs::Metadata;
use std::path::PathBuf;

use bytes::Bytes;

use super::dir::Found;
use super::dir::Resolved;
use crate::file_io;
use crate::file_io::INLINE_READ_MAX;
use crate::file_io::OpenFile;
use crate::file_io::Stamp;
use crate::file_io::response::FileMeta;

/// Larger files are always streamed from disk.
const MAX_CACHED_FILE: u64 = 1024 * 1024;

/// Encodings in slot order: the original first, then its sidecars.
const ENCODINGS: [Option<&str>; 3] = [None, Some("br"), Some("gzip")];

/// A file, by the path that leads a request to it, links included: once a link on the way is
/// changed, the path leads to another file.
#[derive(Clone)]
pub(crate) struct Located {
  pub(crate) path: PathBuf,
  pub(crate) stamp: Stamp,
}

impl Located {
  fn now(&self) -> Option<Stamp> {
    let metadata = std::fs::metadata(&self.path).ok()?;
    Some(Stamp::of(&metadata))
  }

  /// One `stat`: the disk is the source of truth.
  pub(crate) fn is_unchanged(&self) -> bool {
    self.now() == Some(self.stamp)
  }

  pub(crate) fn is_same_file(&self) -> bool {
    self.now().is_some_and(|now| now.same_file(&self.stamp))
  }
}

/// One request path: the file it leads to and the sidecars found next to that.
pub(crate) struct Entry {
  /// The original's path with links resolved; its extension gives the content type.
  pub(crate) name: PathBuf,
  /// The original, if a link inside the root leads to it: then the sidecars, which lie next to
  /// the target, do not tell when that link is changed.
  pub(crate) link: Option<Located>,
  pub(crate) slots: [Slot; 3],
}

pub(crate) enum Slot {
  Missing,
  Disk(Located),
  Memory(Box<Variant>),
}

pub(crate) struct Variant {
  pub(crate) at: Located,
  pub(crate) bytes: Bytes,
  pub(crate) meta: FileMeta,
}

fn open(found: Found) -> Option<(File, Located)> {
  let file = File::open(&found.target).ok()?;
  let metadata = file.metadata().ok().filter(Metadata::is_file)?;
  let at = Located {
    path: found.path,
    stamp: Stamp::of(&metadata),
  };
  Some((file, at))
}

impl Entry {
  /// Opens every variant found and reads those of at most 1 MiB, up to `room` bytes in all. A
  /// variant for `preferred` that stays on the disk is returned open.
  pub(crate) fn load(
    found: Resolved,
    mut room: u64,
    preferred: &[(&str, f32); 2],
  ) -> (Self, Option<OpenFile>) {
    let [br, gzip] = found.sidecars;
    let name = found.original.target.clone();
    let mut files = [const { None::<File> }; 3];
    let mut index = 0;
    let slots = [Some(found.original), br, gzip].map(|variant| {
      let (file, encoding) = (&mut files[index], ENCODINGS[index]);
      index += 1;
      let Some((opened, at)) = variant.and_then(open) else {
        return Slot::Missing;
      };
      let len = at.stamp.len;
      if len > MAX_CACHED_FILE.min(room) {
        *file = Some(opened);
        return Slot::Disk(at);
      }
      match file_io::read_whole(opened, len) {
        Ok(bytes) if bytes.len() as u64 == len => {
          room -= len;
          let meta = FileMeta::new(at.stamp, &name, encoding);
          Slot::Memory(Box::new(Variant { at, bytes, meta }))
        }
        _ => Slot::Disk(at),
      }
    });
    let entry = Self {
      name,
      link: found.link,
      slots,
    };
    let (picked, _) = entry.pick(preferred);
    let file = match (&entry.slots[picked], files[picked].take()) {
      (Slot::Disk(at), Some(file)) => OpenFile::read_blocking(file, at.stamp, INLINE_READ_MAX).ok(),
      _ => None,
    };
    (entry, file)
  }

  /// The slot to answer with, and its encoding: the most preferred sidecar present, else the
  /// original.
  pub(crate) fn pick(&self, preferred: &[(&str, f32); 2]) -> (usize, Option<&'static str>) {
    let index = preferred
      .iter()
      .filter(|(_, quality)| *quality > 0.0)
      .find_map(|(name, _)| {
        let index = (ENCODINGS.iter()).position(|encoding| *encoding == Some(*name))?;
        (!matches!(self.slots[index], Slot::Missing)).then_some(index)
      })
      .unwrap_or(0);
    (index, ENCODINGS[index])
  }

  /// Bytes of contents, and about as many as the rest of the entry takes.
  pub(super) fn memory(&self) -> (u64, u64) {
    let mut contents = 0;
    let mut rest = size_of::<Self>() + self.name.as_os_str().len();
    for slot in &self.slots {
      match slot {
        Slot::Missing => {}
        Slot::Disk(at) => rest += at.path.as_os_str().len(),
        Slot::Memory(variant) => {
          contents += variant.bytes.len() as u64;
          rest += size_of::<Variant>() + variant.at.path.as_os_str().len() + HEADERS;
        }
      }
    }
    (contents, rest as u64)
  }
}

/// About what the header values of one variant take on the heap.
const HEADERS: usize = 200;
