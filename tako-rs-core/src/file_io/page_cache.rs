use std::fs::File;

/// Reads up to `len` bytes from where `file` stands, as far as the page cache holds them and
/// without waiting for the disk. `None` where the file system cannot do that.
#[cfg(target_os = "linux")]
pub(super) fn read(file: &File, len: usize) -> Option<Vec<u8>> {
  use rustix::io::Errno;
  use rustix::io::ReadWriteFlags;

  const CURSOR: u64 = u64::MAX;
  let mut data = vec![0; len];
  let mut into = [std::io::IoSliceMut::new(&mut data)];
  match rustix::io::preadv2(file, &mut into, CURSOR, ReadWriteFlags::NOWAIT) {
    Ok(read) => data.truncate(read),
    Err(Errno::AGAIN | Errno::INTR) => data.clear(),
    Err(_) => return None,
  }
  Some(data)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn read(_: &File, _: usize) -> Option<Vec<u8>> {
  None
}
