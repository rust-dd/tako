use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;

use crate::body::TakoBody;

pub(crate) mod conditional;
pub(crate) mod date;
pub(crate) mod etag;
pub(crate) mod range;
pub(crate) mod response;

/// Bounded chunks of an open file; one opened on a compio thread is polled and dropped there.
pub type FileByteStream = BoxStream<'static, io::Result<Bytes>>;

/// Files up to this size are read by the blocking call that opens them.
const INLINE_READ_MAX: u64 = 128 * 1024;

pub(crate) struct OpenFile {
  source: Source,
  pub(crate) size: u64,
  pub(crate) modified: Option<SystemTime>,
}

enum Source {
  Tokio(tokio::fs::File),
  Read(Bytes),
  #[cfg(feature = "compio")]
  Compio(send_wrapper::SendWrapper<compio::fs::File>),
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
    let file = tokio::fs::File::open(path).await?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() {
      return Err(not_regular());
    }
    Ok(Self {
      source: Source::Tokio(file),
      size: metadata.len(),
      modified: metadata.modified().ok(),
    })
  }

  /// Opens `path` for a static response; off compio a blocking thread reads small files whole.
  pub(crate) async fn open_static(path: PathBuf) -> Option<Self> {
    #[cfg(feature = "compio")]
    if crate::rt::on_compio() {
      return Self::open_compio(&path).await.ok();
    }
    crate::rt::spawn_blocking(move || Self::open_blocking(&path).ok())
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
        size: metadata.len(),
        modified: metadata.modified().ok(),
      })
    })
    .await
  }

  fn open_blocking(path: &Path) -> io::Result<Self> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
      return Err(not_regular());
    }
    let modified = metadata.modified().ok();
    if metadata.len() > INLINE_READ_MAX {
      return Ok(Self {
        source: Source::Tokio(tokio::fs::File::from_std(file)),
        size: metadata.len(),
        modified,
      });
    }
    let mut contents = Vec::with_capacity(metadata.len() as usize);
    file.take(metadata.len()).read_to_end(&mut contents)?;
    Ok(Self {
      size: contents.len() as u64,
      source: Source::Read(Bytes::from(contents)),
      modified,
    })
  }

  /// The body for `length` bytes from `start`; a file already read becomes one buffer.
  pub(crate) async fn into_body(self, start: u64, length: u64) -> io::Result<TakoBody> {
    if let Source::Read(contents) = self.source {
      return Ok(TakoBody::from(
        contents.slice(start as usize..(start + length) as usize),
      ));
    }
    Ok(TakoBody::from_stream(
      self.into_stream(start, length).await?,
    ))
  }

  pub(crate) async fn into_stream(self, start: u64, length: u64) -> io::Result<FileByteStream> {
    match self.source {
      Source::Tokio(mut file) => {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncSeekExt;
        if start != 0 {
          file.seek(std::io::SeekFrom::Start(start)).await?;
        }
        Ok(tokio_util::io::ReaderStream::with_capacity(file.take(length), 64 * 1024).boxed())
      }
      Source::Read(contents) => {
        let range = contents.slice(start as usize..(start + length) as usize);
        Ok(futures_util::stream::once(std::future::ready(Ok(range))).boxed())
      }
      #[cfg(feature = "compio")]
      Source::Compio(file) => Ok(compio_stream(file, start, length)),
    }
  }
}

/// Positional reads, so the stream needs no seek.
#[cfg(feature = "compio")]
fn compio_stream(
  file: send_wrapper::SendWrapper<compio::fs::File>,
  start: u64,
  length: u64,
) -> FileByteStream {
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
