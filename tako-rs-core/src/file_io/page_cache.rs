use std::fs::File;
use std::path::Path;

/// Opens `path` if the kernel knows all of it, so without waiting for the disk.
#[cfg(target_os = "linux")]
pub(super) fn open(path: &Path) -> Option<File> {
  use rustix::fs::Mode;
  use rustix::fs::OFlags;
  use rustix::fs::ResolveFlags;

  // `NONBLOCK` is for a pipe, whose opening waits for a writer.
  let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK;
  let file = rustix::fs::openat2(
    rustix::fs::CWD,
    path,
    flags,
    Mode::empty(),
    ResolveFlags::CACHED,
  );
  file.ok().map(File::from)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn open(_: &Path) -> Option<File> {
  None
}

/// Whether the kernel knows, without asking the disk, that `path` leads nowhere.
#[cfg(target_os = "linux")]
pub(crate) fn known_missing(path: &Path) -> bool {
  use rustix::fs::Mode;
  use rustix::fs::OFlags;
  use rustix::fs::ResolveFlags;
  use rustix::io::Errno;

  let flags = OFlags::PATH | OFlags::CLOEXEC;
  let found = rustix::fs::openat2(
    rustix::fs::CWD,
    path,
    flags,
    Mode::empty(),
    ResolveFlags::CACHED,
  );
  matches!(found, Err(Errno::NOENT | Errno::NOTDIR))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn known_missing(_: &Path) -> bool {
  false
}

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

/// Sends up to `len` bytes of `file` from `start`, where it stands, to `socket` if the page cache
/// holds them all; 0 when the socket is full. `None` leaves them to a read, which may wait.
#[cfg(target_os = "linux")]
pub fn send(
  file: &File,
  start: u64,
  len: usize,
  socket: std::os::fd::BorrowedFd<'_>,
) -> Option<usize> {
  use rustix::io::Errno;

  if !holds(file, start, len as u64) {
    return None;
  }
  match rustix::io::retry_on_intr(|| rustix::fs::sendfile(socket, file, None, len)) {
    // The file was cut short, which the read reports.
    Ok(0) => None,
    Ok(sent) => Some(sent),
    Err(Errno::AGAIN) => Some(0),
    Err(_) => None,
  }
}

/// Whether the page cache holds these bytes. Linux before 6.5 does not say, and later versions
/// only for files the process owns or may write.
#[cfg(target_os = "linux")]
fn holds(file: &File, start: u64, len: u64) -> bool {
  use std::os::fd::AsRawFd;

  use rustix::io::ReadWriteFlags;

  /// The same on every architecture Rust runs on; `libc` lacks it for most.
  const SYS_CACHESTAT: libc::c_long = 451;

  let range = [start, len];
  let mut pages = [0u64; 5];
  // SAFETY: the kernel reads `struct cachestat_range`, two `u64`, and writes `struct cachestat`,
  // five of them, the first being the pages that are cached.
  let status = unsafe {
    libc::syscall(
      SYS_CACHESTAT,
      file.as_raw_fd(),
      range.as_ptr(),
      pages.as_mut_ptr(),
      0,
    )
  };
  let page = rustix::param::page_size() as u64;
  let last = start + len - 1;
  if status != 0 || pages[0] <= last / page - start / page {
    return false;
  }
  // Pages still on their way from the disk count as cached, and the last ones arrive last.
  let mut byte = [0];
  let mut into = [std::io::IoSliceMut::new(&mut byte)];
  rustix::io::preadv2(file, &mut into, last, ReadWriteFlags::NOWAIT) == Ok(1)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn read(_: &File, _: usize) -> Option<Vec<u8>> {
  None
}
