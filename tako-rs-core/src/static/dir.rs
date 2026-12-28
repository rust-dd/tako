use std::path::Path;
use std::path::PathBuf;

use http::HeaderValue;

use super::cache::FileCache;
use crate::local_arc::LocalArc;

/// Default bytes of small files kept in memory per [`ServeDir`].
const DEFAULT_CACHE_CAPACITY: u64 = 64 * 1024 * 1024;

/// Dotfiles are denied by default. Keep the tree read-only to untrusted processes: the canonical
/// path check cannot stop a concurrent swap of a path component.
#[derive(Clone)]
#[doc(alias = "static")]
#[doc(alias = "serve_dir")]
pub struct ServeDir {
  /// A clone on a worker counts on that worker's handle, as a handler clones it per request.
  pub(crate) config: LocalArc<DirectoryConfig>,
}

pub(crate) struct DirectoryConfig {
  pub(crate) base: PathBuf,
  pub(crate) fallback: Option<PathBuf>,
  pub(crate) index_files: Vec<String>,
  pub(crate) precompressed: PrecompressedPolicy,
  pub(crate) allow_dotfiles: bool,
  pub(crate) cache_control: Option<HeaderValue>,
  pub(crate) cache: Option<FileCache>,
}

/// Where a request path leads on disk.
pub(crate) struct Resolved {
  pub(crate) target: PathBuf,
  /// Enabled `.br` and `.gz` sidecars that exist, in that order.
  pub(crate) sidecars: [Option<PathBuf>; 2],
  pub(crate) fallback: bool,
}

/// Precompressed sidecars to negotiate through `Accept-Encoding`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PrecompressedPolicy {
  /// Enable `<file>.br`.
  pub brotli: bool,
  /// Enable `<file>.gz`.
  pub gzip: bool,
}

impl PrecompressedPolicy {
  pub const fn both() -> Self {
    Self {
      brotli: true,
      gzip: true,
    }
  }
  pub const fn brotli_only() -> Self {
    Self {
      brotli: true,
      gzip: false,
    }
  }
  pub const fn gzip_only() -> Self {
    Self {
      brotli: false,
      gzip: true,
    }
  }
}

#[must_use]
pub struct ServeDirBuilder {
  config: DirectoryConfig,
  cache_capacity: u64,
}

impl ServeDirBuilder {
  pub fn new(base: impl Into<PathBuf>) -> Self {
    Self {
      config: DirectoryConfig {
        base: base.into(),
        fallback: None,
        index_files: vec!["index.html".into(), "index.htm".into()],
        precompressed: PrecompressedPolicy::default(),
        allow_dotfiles: false,
        cache_control: None,
        cache: None,
      },
      cache_capacity: DEFAULT_CACHE_CAPACITY,
    }
  }

  /// Served for missing paths, even from outside the root; rejected traversal and dotfile
  /// requests never get it.
  pub fn fallback(mut self, path: impl Into<PathBuf>) -> Self {
    self.config.fallback = Some(path.into());
    self
  }

  /// Defaults to `index.html`, then `index.htm`.
  pub fn index_files<I, S>(mut self, names: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<String>,
  {
    self.config.index_files = names.into_iter().map(Into::into).collect();
    self
  }

  pub fn precompressed(mut self, policy: PrecompressedPolicy) -> Self {
    self.config.precompressed = policy;
    self
  }

  /// Allow dotfile path components, including `.well-known`. Defaults to false.
  pub fn allow_dotfiles(mut self, allow: bool) -> Self {
    self.config.allow_dotfiles = allow;
    self
  }

  /// Set Cache-Control on successful and not-modified responses.
  pub fn cache_control(mut self, value: HeaderValue) -> Self {
    self.config.cache_control = Some(value);
    self
  }

  /// Bytes of files up to 1 MiB kept in memory, re-checked with one `stat` per request so a
  /// replaced file is served at once. Defaults to 64 MiB; 0 reads every request from disk.
  pub fn cache_capacity(mut self, bytes: u64) -> Self {
    self.cache_capacity = bytes;
    self
  }

  pub fn build(mut self) -> ServeDir {
    self.config.cache = (self.cache_capacity > 0).then(|| FileCache::new(self.cache_capacity));
    ServeDir {
      config: LocalArc::new(self.config),
    }
  }
}

impl ServeDir {
  pub fn builder(base: impl Into<PathBuf>) -> ServeDirBuilder {
    ServeDirBuilder::new(base)
  }
}

impl DirectoryConfig {
  /// Blocking: canonicalizes and checks every candidate against the root.
  pub(crate) fn resolve(&self, relative: &str) -> Option<Resolved> {
    let base = self.base.canonicalize().ok()?;
    let found = self
      .within_base(&base.join(relative), &base)
      .and_then(|path| {
        if path.is_dir() {
          self
            .index_files
            .iter()
            .filter(|index| self.valid_relative(index))
            .find_map(|index| {
              let path = self.within_base(&path.join(index), &base)?;
              path.is_file().then_some(path)
            })
        } else {
          path.is_file().then_some(path)
        }
      });
    let (target, fallback) = match found {
      Some(target) => (target, false),
      None => (self.fallback.clone().filter(|path| path.is_file())?, true),
    };
    let sidecar = |enabled: bool, extension: &str| {
      if !enabled {
        return None;
      }
      let mut sidecar = target.as_os_str().to_owned();
      sidecar.push(extension);
      let path = self.within_base(&PathBuf::from(sidecar), &base)?;
      path.is_file().then_some(path)
    };
    let sidecars = [
      sidecar(self.precompressed.brotli, ".br"),
      sidecar(self.precompressed.gzip, ".gz"),
    ];
    Some(Resolved {
      target,
      sidecars,
      fallback,
    })
  }

  pub(crate) fn valid_relative(&self, path: &str) -> bool {
    !path.contains(['\0', '\\'])
      && path.split('/').all(|segment| {
        segment != "." && segment != ".." && (self.allow_dotfiles || !segment.starts_with('.'))
      })
      && Path::new(path)
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
  }

  pub(crate) fn within_base(&self, path: &Path, base: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    let relative = canonical.strip_prefix(base).ok()?;
    if !self.allow_dotfiles
      && relative
        .components()
        .any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
    {
      return None;
    }
    Some(canonical)
  }
}
