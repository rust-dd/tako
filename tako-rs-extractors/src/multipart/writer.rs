use std::fs::File;
use std::future::poll_fn;
use std::io;
use std::io::IoSlice;
use std::io::Write;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use bytes::Buf;
use bytes::Bytes;
use uuid::Uuid;

use super::Field;
use super::cleanup::TempFileCleanup;
use super::runtime::blocking;

/// A write goes to another thread and back, so data gather this far while more are there.
const BATCH: usize = 128 * 1024;
/// What may gather while a write runs, before the client has to wait.
const MAX_WAITING: usize = 384 * 1024;
const MAX_PIECES: usize = 1024;
const MAX_SLICES: usize = 64;

type Running = Pin<Box<dyn Future<Output = io::Result<UploadWriter>> + Send>>;

/// The data of one field on their way to a file, which is created with the first write.
#[derive(Default)]
pub(super) struct Upload {
  writer: Option<UploadWriter>,
  running: Option<Running>,
  batch: Vec<Bytes>,
  waiting: usize,
}

impl Upload {
  pub(super) fn push(&mut self, data: Bytes) {
    self.waiting += data.len();
    self.batch.push(data);
  }

  /// Takes the rest of `field`. One batch gathers while the one before is written, but none
  /// waits in memory for a slow client.
  pub(super) fn poll_receive(
    &mut self,
    field: &mut Field<'_>,
    cx: &mut Context<'_>,
  ) -> Poll<anyhow::Result<()>> {
    loop {
      let writing = self.poll_running(cx)?.is_pending();
      let small = self.waiting < BATCH && self.batch.len() < MAX_SLICES;
      if !writing && !small {
        self.write();
        continue;
      }
      if self.waiting >= MAX_WAITING || self.batch.len() >= MAX_PIECES {
        return Poll::Pending;
      }
      match field.poll_chunk(cx)? {
        Poll::Ready(Some(data)) => self.push(data),
        Poll::Ready(None) => return Poll::Ready(Ok(())),
        Poll::Pending if writing || self.waiting == 0 => return Poll::Pending,
        Poll::Pending => self.write(),
      }
    }
  }

  fn poll_running(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    if let Some(running) = &mut self.running {
      let writer = ready!(running.as_mut().poll(cx));
      self.running = None;
      self.writer = Some(writer?);
    }
    Poll::Ready(Ok(()))
  }

  fn write(&mut self) {
    let writer = self.writer.take();
    let mut batch = std::mem::take(&mut self.batch);
    self.waiting = 0;
    self.running = Some(Box::pin(blocking(move || {
      let mut writer = writer.map_or_else(UploadWriter::create_blocking, Ok)?;
      writer.write_blocking(&mut batch)?;
      Ok(writer)
    })));
  }

  pub(super) async fn finish(mut self) -> io::Result<(PathBuf, u64, TempFileCleanup)> {
    poll_fn(|cx| self.poll_running(cx)).await?;
    if self.writer.is_none() || !self.batch.is_empty() {
      self.write();
      poll_fn(|cx| self.poll_running(cx)).await?;
    }
    let writer = (self.writer).ok_or_else(|| io::Error::other("no upload file"))?;
    Ok((writer.path, writer.size, writer.cleanup))
  }
}

/// File and guard travel together through blocking operations, including cancelled ones.
struct UploadWriter {
  file: File,
  path: PathBuf,
  size: u64,
  cleanup: TempFileCleanup,
}

impl UploadWriter {
  fn create_blocking() -> io::Result<Self> {
    // Client names must never influence a filesystem path.
    let path = std::env::temp_dir().join(format!("upload-{}", Uuid::new_v4()));
    let mut options = File::options();
    options.write(true).create_new(true);
    // The folder is shared with every user of the machine.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&path)?;
    Ok(Self {
      file,
      cleanup: TempFileCleanup::for_path(path.clone()),
      path,
      size: 0,
    })
  }

  fn write_blocking(&mut self, mut batch: &mut [Bytes]) -> io::Result<()> {
    while let Some(at) = batch.iter().position(|data| !data.is_empty()) {
      batch = &mut batch[at..];
      let mut slices = [IoSlice::new(&[]); MAX_SLICES];
      for (slice, data) in slices.iter_mut().zip(batch.iter()) {
        *slice = IoSlice::new(data);
      }
      let count = batch.len().min(MAX_SLICES);
      let mut written = match self.file.write_vectored(&slices[..count]) {
        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
        Ok(written) => written,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
        Err(error) => return Err(error),
      };
      self.size += written as u64;
      for data in batch.iter_mut() {
        let len = written.min(data.len());
        data.advance(len);
        written -= len;
      }
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests;
