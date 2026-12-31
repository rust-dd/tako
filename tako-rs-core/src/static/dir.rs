use std::fs::Metadata;
use std::path::Path;
use std::path::PathBuf;

use http::HeaderValue;

use super::cache::FileCache;
use super::entry::Located;
use crate::file_io::Stamp;
use crate::local_arc::LocalArc;

/// Default bytes of small files kept in memory per [`ServeDir`].
const DEFAULT_CACHE_CAPACITY: u64 = 64 * 1024 * 1024;

/// Dotfiles are denied by default. Keep the tree read-only to untrusted processes: the canonical
/// path check cannot stop a concurrent swap of a path component.
#[derive(Clone)]
#[doc(alias = "static")]
#[doc(alias = "serve_dir")]
pub struct ServeDir {
  /// A clone on a worker counts on that worker's handle, as a handler may clone it per request.
  pub(crate) config: LocalArc<DirectoryConfig>,
}

pub(crate) struct DirectoryConfig {
  pub(crate) base: PathBuf,
  pub(crate) fallback: Option<PathBuf>,
  pub(crate) index_files: Vec<String>,
  pub(crate) precompressed: PrecompressedPolicy,
  pub(crate) allow_dotfiles: bool,
  pub(crate) cache_control: Option<HeaderValue>,
  pub(crate) cache: FileCache,
}

/// Where a request path leads on disk.
pub(crate) struct Resolved {
  pub(crate) original: Found,
  /// The original, if a link inside the root leads to it.
  pub(crate) link: Option<Located>,
  /// Enabled `.br` and `.gz` sidecars that exist, in that order.
  pub(crate) sidecars: [Option<Found>; 2],
  /// The index of a directory asked for without its slash, which would misplace relative links.
  pub(crate) lacks_slash: bool,
}

pub(crate) struct Found {
  /// The checked file, links resolved.
  pub(crate) target: PathBuf,
  /// The way there through links, which shows later whether they were changed.
  pub(crate) path: PathBuf,
}

/// Precompressed sidecars to negotiate through `Accept-Encoding`.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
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
        cache: FileCache::new(DEFAULT_CACHE_CAPACITY),
      },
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
  /// replaced file is served at once. Defaults to 64 MiB; 0 reads every file from disk.
  pub fn cache_capacity(mut self, bytes: u64) -> Self {
    self.config.cache = FileCache::new(bytes);
    self
  }

  pub fn build(self) -> ServeDir {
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
    let root = self.base.canonicalize().ok()?;
    let mut unlinked = root.join(relative);
    let mut path = self.base.join(relative);
    let mut target = self.within(&root, &unlinked)?;
    let mut metadata = target.metadata().ok()?;
    let is_dir = metadata.is_dir();
    if is_dir {
      let mut names = (self.index_files.iter()).filter(|name| self.valid_relative(name));
      let (index, name);
      (index, name, target, metadata) = names.find_map(|name| {
        let index = unlinked.join(name);
        let target = self.within(&root, &index)?;
        let metadata = target.metadata().ok().filter(Metadata::is_file)?;
        Some((index, name, target, metadata))
      })?;
      unlinked = index;
      path.push(name);
    }
    // `file/` names a directory, which not every system insists on.
    if !metadata.is_file() || (relative.ends_with('/') && !is_dir) {
      return None;
    }
    let linked = target != unlinked;
    let beside = if linked { &target } else { &path };
    Some(Resolved {
      sidecars: self.sidecars(&root, &target, beside),
      link: linked.then(|| Located {
        path: path.clone(),
        stamp: Stamp::of(&metadata),
      }),
      original: Found { target, path },
      lacks_slash: is_dir && !relative.is_empty() && !relative.ends_with('/'),
    })
  }

  /// Blocking, as [`resolve`](Self::resolve), but the fallback may lie outside the root.
  pub(crate) fn resolve_fallback(&self) -> Option<Resolved> {
    let path = self.fallback.clone().filter(|path| path.is_file())?;
    let root = self.base.canonicalize().ok()?;
    Some(Resolved {
      sidecars: self.sidecars(&root, &path, &path),
      link: None,
      original: Found {
        target: path.clone(),
        path,
      },
      lacks_slash: false,
    })
  }

  /// The sidecars next to `target`, which `path` leads to.
  fn sidecars(&self, root: &Path, target: &Path, path: &Path) -> [Option<Found>; 2] {
    let PrecompressedPolicy { brotli, gzip } = self.precompressed;
    [(brotli, ".br"), (gzip, ".gz")].map(|(enabled, extension)| {
      let beside = |path: &Path| {
        let mut path = path.as_os_str().to_owned();
        path.push(extension);
        PathBuf::from(path)
      };
      let target = enabled.then(|| self.within(root, &beside(target)))??;
      target.is_file().then(|| Found {
        path: beside(path),
        target,
      })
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

  /// `path` with links resolved, if that is inside `root` and no dotfile.
  fn within(&self, root: &Path, path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    let relative = canonical.strip_prefix(root).ok()?;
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
