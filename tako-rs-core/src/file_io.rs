use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use futures_util::Stream;
#[cfg(feature = "compio")]
use futures_util::StreamExt;
#[cfg(feature = "compio")]
use futures_util::stream::BoxStream;

use self::read_ahead::ReadAhead;
pub(crate) use self::stamp::Stamp;
use crate::body::TakoBody;

pub(crate) mod conditional;
pub(crate) mod date;
pub(crate) mod etag;
pub(crate) mod page_cache;
pub(crate) mod range;
mod read_ahead;
pub(crate) mod response;
mod stamp;

/// Bounded chunks of an open file; one opened on a compio thread is polled and dropped there.
pub struct FileByteStream(Chunks);

enum Chunks {
  Ahead(ReadAhead),
  Read(Option<Bytes>),
  #[cfg(feature = "compio")]
  Compio(BoxStream<'static, io::Result<Bytes>>),
}

impl FileByteStream {
  /// The bytes left, if a connection can send them itself.
  pub(crate) fn sendable(&self) -> Option<u64> {
    let Chunks::Ahead(chunks) = &self.0 else {
      return None;
    };
    chunks.unread()
  }

  /// See [`ReadAhead::poll_send`].
  pub(crate) fn poll_send(
    &mut self,
    max: usize,
    send: impl FnOnce(&std::fs::File, u64, usize) -> Poll<Option<usize>>,
  ) -> Poll<Option<usize>> {
    let Chunks::Ahead(chunks) = &mut self.0 else {
      return Poll::Ready(None);
    };
    chunks.poll_send(max, send)
  }
}

impl std::fmt::Debug for FileByteStream {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("FileByteStream").finish_non_exhaustive()
  }
}

impl Stream for FileByteStream {
  type Item = io::Result<Bytes>;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    match &mut self.get_mut().0 {
      Chunks::Ahead(chunks) => Pin::new(chunks).poll_next(cx),
      Chunks::Read(contents) => Poll::Ready(contents.take().map(Ok)),
      #[cfg(feature = "compio")]
      Chunks::Compio(chunks) => chunks.poll_next_unpin(cx),
    }
  }
}

/// Files up to this size are read by the blocking call that opens them.
pub(crate) const INLINE_READ_MAX: u64 = 128 * 1024;

pub(crate) struct OpenFile {
  source: Source,
  /// The length is that of the contents, if they were read.
  pub(crate) stamp: Stamp,
}

enum Source {
  File(std::fs::File),
  Read(Bytes),
  #[cfg(feature = "compio")]
  Compio(send_wrapper::SendWrapper<compio::fs::File>),
}

/// The first `len` bytes of `file`, or fewer if it was cut short.
pub(crate) fn read_whole(file: std::fs::File, len: u64) -> io::Result<Bytes> {
  let mut contents = Vec::with_capacity(len as usize);
  file.take(len).read_to_end(&mut contents)?;
  Ok(Bytes::from(contents))
}

fn not_regular() -> io::Error {
  io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")
}

impl OpenFile {
  /// Opens `path` on the caller's runtime without reading it.
  #[cfg(feature = "file-stream")]
  pub(crate) async fn open(path: &Path) -> io::Result<Self> {
    #[cfg(feature = "compio")]
    if crate::rt::on_compio() {
      return Self::open_compio(path).await;
    }
    if let Some(file) = Self::open_cached(path, 0) {
      return Ok(file);
    }
    let path = path.to_path_buf();
    crate::rt::spawn_blocking(move || Self::open_blocking(&path, 0))
      .await
      .unwrap_or_else(|| Err(io::Error::other("opening the file failed")))
  }

  /// Opens `path` for a static response; off compio small files are read whole.
  pub(crate) async fn open_static(path: &Path) -> Option<Self> {
    #[cfg(feature = "compio")]
    if crate::rt::on_compio() {
      return Self::open_compio(path).await.ok();
    }
    if let Some(file) = Self::open_cached(path, INLINE_READ_MAX) {
      return Some(file);
    }
    let path = path.to_owned();
    crate::rt::spawn_blocking(move || Self::open_blocking(&path, INLINE_READ_MAX).ok())
      .await
      .flatten()
  }

  #[cfg(feature = "compio")]
  async fn open_compio(path: &Path) -> io::Result<Self> {
    send_wrapper::SendWrapper::new(async {
      let file = compio::fs::File::open(path).await?;
      let metadata = file.metadata().await?;
      if !metadata.is_file() {
        return Err(not_regular());
      }
      Ok(Self {
        source: Source::Compio(send_wrapper::SendWrapper::new(file)),
        stamp: Stamp::of_compio(&metadata),
      })
    })
    .await
  }

  /// [`open_blocking`](Self::open_blocking) for a file the kernel has at hand, which spares a
  /// trip to another thread.
  fn open_cached(path: &Path, inline: u64) -> Option<Self> {
    let file = page_cache::open(path)?;
    let metadata = file.metadata().ok().filter(std::fs::Metadata::is_file)?;
    let source = if metadata.len() > inline {
      Source::File(file)
    } else {
      let contents = page_cache::read(&file, metadata.len() as usize)?;
      if contents.len() as u64 != metadata.len() {
        return None;
      }
      Source::Read(Bytes::from(contents))
    };
    Some(Self {
      source,
      stamp: Stamp::of(&metadata),
    })
  }

  /// Reads files of up to `inline` bytes whole.
  fn open_blocking(path: &Path, inline: u64) -> io::Result<Self> {
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
      return Err(not_regular());
    }
    Self::read_blocking(file, Stamp::of(&metadata), inline)
  }

  /// A file just opened, whose contents are read if they have at most `inline` bytes.
  pub(crate) fn read_blocking(
    file: std::fs::File,
    mut stamp: Stamp,
    inline: u64,
  ) -> io::Result<Self> {
    let source = if stamp.len > inline {
      Source::File(file)
    } else {
      let contents = read_whole(file, stamp.len)?;
      stamp.len = contents.len() as u64;
      Source::Read(contents)
    };
    Ok(Self { source, stamp })
  }

  #[cfg(feature = "compio")]
  pub(crate) fn is_read(&self) -> bool {
    matches!(self.source, Source::Read(_))
  }

  /// The body for `length` bytes from `start`; a file already read becomes one buffer.
  pub(crate) fn into_body(self, start: u64, length: u64) -> io::Result<TakoBody> {
    if let Source::Read(contents) = self.source {
      return Ok(TakoBody::from(
        contents.slice(start as usize..(start + length) as usize),
      ));
    }
    Ok(TakoBody::file(self.into_stream(start, length)?))
  }

  pub(crate) fn into_stream(self, start: u64, length: u64) -> io::Result<FileByteStream> {
    Ok(FileByteStream(match self.source {
      Source::File(mut file) => {
        // Only moves the cursor, so it does not block.
        file.seek(SeekFrom::Start(start))?;
        Chunks::Ahead(ReadAhead::new(file, start, length))
      }
      Source::Read(contents) => {
        let range = contents.slice(start as usize..(start + length) as usize);
        Chunks::Read((!range.is_empty()).then_some(range))
      }
      #[cfg(feature = "compio")]
      Source::Compio(file) => Chunks::Compio(compio_stream(file, start, length)),
    }))
  }
}

/// Positional reads, so the stream needs no seek.
#[cfg(feature = "compio")]
fn compio_stream(
  file: send_wrapper::SendWrapper<compio::fs::File>,
  start: u64,
  length: u64,
) -> BoxStream<'static, io::Result<Bytes>> {
  use compio::io::AsyncReadAt;
  futures_util::stream::try_unfold((file, start, length), |(file, offset, remaining)| {
    send_wrapper::SendWrapper::new(async move {
      if remaining == 0 {
        return Ok(None);
      }
      let buffer = Vec::with_capacity(remaining.min(64 * 1024) as usize);
      let compio::BufResult(read, buffer) = file.read_at(buffer, offset).await;
      let read = read?;
      if read == 0 {
        return Err(io::Error::new(
          io::ErrorKind::UnexpectedEof,
          "file truncated during transfer",
        ));
      }
      Ok(Some((
        Bytes::from(buffer),
        (file, offset + read as u64, remaining - read as u64),
      )))
    })
  })
  .boxed()
}
