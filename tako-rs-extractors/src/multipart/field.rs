use std::future::poll_fn;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use tako_rs_core::extractors::body::Parts;

use super::Field;
use super::MultipartConfig;
pub use super::cleanup::TempFileCleanup;
use super::content::with_whole_data;
use super::runtime;
use super::writer::Upload;

/// A type built from one multipart file field.
///
/// # Examples
///
/// ```rust
/// use tako::extractors::multipart::{Field, FromMultipartField};
/// use serde::{Serialize, Deserialize};
///
/// #[derive(Serialize, Deserialize)]
/// struct CustomFile {
///     name: String,
///     size: usize,
/// }
///
/// impl FromMultipartField for CustomFile {
///     async fn from_field(field: Field<'_>) -> anyhow::Result<Self> {
///         let name = field.file_name().unwrap_or("unknown").to_string();
///         let data = field.bytes().await?;
///         Ok(CustomFile {
///             name,
///             size: data.len(),
///         })
///     }
/// }
/// ```
pub trait FromMultipartField: Serialize + Sized {
  /// An error rejects the request with 400.
  fn from_field(field: Field<'_>)
  -> impl std::future::Future<Output = anyhow::Result<Self>> + Send;

  /// What the typed extractor calls, with the request's resolved config; defaults to `from_field`.
  fn from_field_with(
    field: Field<'_>,
    _config: &MultipartConfig,
  ) -> impl std::future::Future<Output = anyhow::Result<Self>> + Send {
    Self::from_field(field)
  }

  /// The most bytes of one field kept in memory, which count toward the
  /// [memory budget](tako_rs_core::budget); a field past it is written to disk whole.
  fn memory_limit(_config: &MultipartConfig) -> u64 {
    u64::MAX
  }

  /// Transfers a temp-file guard through typed deserialization. Custom wrappers around
  /// [`UploadedFile`] should delegate to the wrapped file; other types can use the default.
  fn take_cleanup(&mut self) -> TempFileCleanup {
    TempFileCleanup::default()
  }
}

/// A file field streamed to a temp file, deleted on drop unless [`UploadedFile::persist`] or
/// [`UploadedFile::disarm_cleanup`] runs first.
#[derive(Debug, Serialize)]
pub struct UploadedFile {
  /// The client-supplied name; it never influences `path`.
  pub file_name: Option<String>,
  /// The content type the client declared for the part.
  pub content_type: Option<String>,
  /// The temp file.
  pub path: PathBuf,
  /// Bytes written to `path`.
  pub size: u64,
  #[serde(skip)]
  cleanup: TempFileCleanup,
}

impl<'de> Deserialize<'de> for UploadedFile {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    #[derive(Deserialize)]
    #[serde(rename = "UploadedFile")]
    struct Metadata {
      file_name: Option<String>,
      content_type: Option<String>,
      path: PathBuf,
      size: u64,
    }

    let metadata = Metadata::deserialize(deserializer)?;
    Ok(Self {
      cleanup: TempFileCleanup::claim(&metadata.path),
      file_name: metadata.file_name,
      content_type: metadata.content_type,
      path: metadata.path,
      size: metadata.size,
    })
  }
}

impl UploadedFile {
  /// Writes what is left of `field` to a file, behind the data in `upload`.
  async fn write(mut field: Field<'_>, mut upload: Upload) -> anyhow::Result<Self> {
    poll_fn(|cx| upload.poll_receive(&mut field, cx)).await?;
    let (path, size, cleanup) = upload.finish().await?;
    let (file_name, content_type) = field.take_file();
    Ok(Self {
      file_name,
      content_type,
      path,
      size,
      cleanup,
    })
  }

  /// Keeps the temp file on drop, for when the caller already moved it.
  pub fn disarm_cleanup(&mut self) {
    self.cleanup.disarm();
  }

  /// Renames the temp file to `dest`; on success `path` becomes `dest` and the cleanup is disarmed.
  pub async fn persist(&mut self, dest: PathBuf) -> std::io::Result<()> {
    let source = self.path.clone();
    self.path = runtime::blocking(move || {
      std::fs::rename(source, &dest)?;
      Ok(dest)
    })
    .await?;
    self.cleanup.disarm();
    Ok(())
  }
}

impl FromMultipartField for UploadedFile {
  fn memory_limit(_config: &MultipartConfig) -> u64 {
    0
  }

  fn take_cleanup(&mut self) -> TempFileCleanup {
    std::mem::take(&mut self.cleanup)
  }

  async fn from_field(field: Field<'_>) -> anyhow::Result<Self> {
    Self::write(field, Upload::default()).await
  }
}

/// A file field held in memory.
#[derive(Debug, Serialize, Deserialize)]
pub struct InMemoryFile {
  /// The client-supplied name.
  pub file_name: Option<String>,
  /// The content type the client declared for the part.
  pub content_type: Option<String>,
  /// The field's bytes.
  #[serde(with = "serde_bytes")]
  pub data: Vec<u8>,
}

impl FromMultipartField for InMemoryFile {
  async fn from_field(mut field: Field<'_>) -> anyhow::Result<Self> {
    let (file_name, content_type) = field.take_file();
    let data = field.bytes().await?.into();
    Ok(Self {
      file_name,
      content_type,
      data,
    })
  }
}

/// A file field kept in memory, or spilled to disk past the config's `disk_spill_threshold`;
/// called directly through `from_field`, it reads the process-global [`MultipartConfig`].
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum BufferedUploadedFile {
  Memory(InMemoryFile),
  Disk(UploadedFile),
}

impl<'de> Deserialize<'de> for BufferedUploadedFile {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    mod untagged {
      #[derive(serde::Deserialize)]
      #[serde(untagged)]
      pub(super) enum BufferedUploadedFile {
        Memory(super::InMemoryFile),
        Disk(super::UploadedFile),
      }
    }

    with_whole_data(|| untagged::BufferedUploadedFile::deserialize(deserializer)).map(|file| {
      match file {
        untagged::BufferedUploadedFile::Memory(file) => Self::Memory(file),
        untagged::BufferedUploadedFile::Disk(file) => Self::Disk(file),
      }
    })
  }
}

impl FromMultipartField for BufferedUploadedFile {
  fn memory_limit(config: &MultipartConfig) -> u64 {
    config.disk_spill_threshold.unwrap_or(u64::MAX)
  }

  fn take_cleanup(&mut self) -> TempFileCleanup {
    match self {
      Self::Memory(_) => TempFileCleanup::default(),
      Self::Disk(file) => file.take_cleanup(),
    }
  }

  fn from_field(
    field: Field<'_>,
  ) -> impl std::future::Future<Output = anyhow::Result<Self>> + Send {
    let threshold =
      tako_rs_core::state::get_state::<MultipartConfig>().and_then(|cfg| cfg.disk_spill_threshold);
    buffer_or_spill(field, threshold)
  }

  fn from_field_with(
    field: Field<'_>,
    config: &MultipartConfig,
  ) -> impl std::future::Future<Output = anyhow::Result<Self>> + Send {
    buffer_or_spill(field, config.disk_spill_threshold)
  }
}

async fn buffer_or_spill(
  mut field: Field<'_>,
  threshold: Option<u64>,
) -> anyhow::Result<BufferedUploadedFile> {
  let threshold = threshold.map_or(usize::MAX, |bytes| {
    usize::try_from(bytes).unwrap_or(usize::MAX)
  });
  let mut parts = Parts::new(field.left().min(threshold));
  while let Some(data) = field.chunk().await? {
    parts.push(data);
    if parts.len() > threshold {
      let mut upload = Upload::default();
      upload.push(parts.finish());
      let file = UploadedFile::write(field, upload).await?;
      return Ok(BufferedUploadedFile::Disk(file));
    }
  }
  let (file_name, content_type) = field.take_file();
  Ok(BufferedUploadedFile::Memory(InMemoryFile {
    file_name,
    content_type,
    data: parts.finish().into(),
  }))
}
