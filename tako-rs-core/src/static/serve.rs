use std::borrow::Cow;
use std::sync::Arc;

use http::HeaderMap;
use http::StatusCode;
use http::Uri;
use http::header;
use http::request::Parts;

use super::cache::Held;
use super::dir::ServeDir;
use super::entry::Entry;
use super::entry::Located;
use super::entry::Slot;
use crate::file_io::OpenFile;
use crate::file_io::page_cache;
use crate::file_io::response;
use crate::file_io::response::Contents;
use crate::redirect::Redirect;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

/// Where the cache keeps the fallback; `valid_relative` lets no request ask for it.
const FALLBACK: &str = ".";

/// The sidecar encodings a client takes, most preferred first.
type Preferred = [(&'static str, f32); 2];

enum Loaded {
  /// With the file to answer from, if it is open already.
  Entry(Arc<Held>, Option<OpenFile>),
  /// The path leads nowhere, and the cache has the fallback.
  Fallback,
  /// The path leads to the index of a directory, but for its last slash.
  Unslashed,
}

impl ServeDir {
  /// Serves GET and HEAD, percent-decoding the path before checking it; other methods get 405.
  /// A directory with an index file, asked for without its last slash, gets a 308 to add it.
  pub async fn handle(&self, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    if let Some(response) = response::method_error(&parts) {
      return response;
    }
    let Ok(decoded) = percent_encoding::percent_decode_str(parts.uri.path()).decode_utf8() else {
      return StatusCode::NOT_FOUND.into_response();
    };
    let relative = decoded.trim_start_matches('/');
    if !relative.is_empty() && !self.config.valid_relative(relative) {
      return StatusCode::NOT_FOUND.into_response();
    }
    let relative = &*single_slashes(relative);
    let preferred = self.preferred(&parts.headers);
    let held = self.kept(relative, &preferred);
    if let Some(held) = &held
      && let Some(response) = self.memory_response(held, &preferred, &parts)
    {
      return response;
    }
    self
      .find(relative, held, &preferred, &parts)
      .await
      .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
  }

  /// What the cache has for `key`, unless the disk has changed since.
  fn kept(&self, key: &str, preferred: &Preferred) -> Option<Arc<Held>> {
    let held = self.config.cache.get(key)?;
    let entry = held.entry();
    let (slot, encoding) = entry.pick(preferred);
    let link = entry.link.as_ref().filter(|_| encoding.is_some());
    let fresh = link.is_none_or(Located::is_same_file)
      && match &entry.slots[slot] {
        Slot::Memory(variant) => variant.at.is_unchanged(),
        // Seen when it is opened.
        _ => true,
      };
    if !fresh {
      self.config.cache.remove(&held);
      return None;
    }
    Some(held)
  }

  /// The way without waiting, which is why it is no part of `find`: most requests take it.
  fn memory_response(&self, held: &Held, preferred: &Preferred, parts: &Parts) -> Option<Response> {
    let (slot, encoding) = held.entry().pick(preferred);
    let (bytes, meta) = held.contents(slot)?;
    let contents = Contents::Memory(bytes.clone());
    let response = response::respond(
      meta,
      contents,
      encoding,
      self.varies(),
      self.config.cache_control.as_ref(),
      parts,
    );
    Some(response.unwrap_or_else(failed))
  }

  /// `None` if the path of the entry now leads to another file, or to none.
  async fn disk_response(
    &self,
    held: &Held,
    file: Option<OpenFile>,
    preferred: &Preferred,
    parts: &Parts,
  ) -> Option<Response> {
    let entry = held.entry();
    let (slot, encoding) = entry.pick(preferred);
    let Slot::Disk(at) = &entry.slots[slot] else {
      return None;
    };
    let file = match file {
      Some(file) => file,
      None => OpenFile::open_static(&at.path).await?,
    };
    if !file.stamp.same_file(&at.stamp) {
      return None;
    }
    let response = response::serve(
      file,
      &entry.name,
      encoding,
      self.varies(),
      self.config.cache_control.as_ref(),
      parts,
    );
    Some(response.unwrap_or_else(failed))
  }

  async fn find(
    &self,
    relative: &str,
    held: Option<Arc<Held>>,
    preferred: &Preferred,
    parts: &Parts,
  ) -> Option<Response> {
    if let Some(held) = held {
      if let Some(response) = self.disk_response(&held, None, preferred, parts).await {
        return Some(response);
      }
      self.config.cache.remove(&held);
    }
    if page_cache::known_missing(&self.config.base.join(relative)) {
      self.config.fallback.as_ref()?;
      if let Some(response) = self.fallback(preferred, parts).await {
        return Some(response);
      }
    }
    // Again when a file was replaced right after it was found.
    for _ in 0..3 {
      let response = match self.load(relative, preferred).await? {
        Loaded::Fallback => self.fallback(preferred, parts).await,
        Loaded::Unslashed => return Some(with_slash(&parts.uri)),
        Loaded::Entry(held, file) => match self.memory_response(&held, preferred, parts) {
          None => self.disk_response(&held, file, preferred, parts).await,
          response => response,
        },
      };
      if response.is_some() {
        return response;
      }
    }
    None
  }

  /// The fallback, if the cache has it and it is unchanged.
  async fn fallback(&self, preferred: &Preferred, parts: &Parts) -> Option<Response> {
    let held = self.kept(FALLBACK, preferred)?;
    if let Some(response) = self.memory_response(&held, preferred, parts) {
      return Some(response);
    }
    let response = self.disk_response(&held, None, preferred, parts).await;
    if response.is_none() {
      self.config.cache.remove(&held);
    }
    response
  }

  /// Resolves `relative` on a blocking thread, or else the fallback.
  async fn load(&self, relative: &str, preferred: &Preferred) -> Option<Loaded> {
    let cache = &self.config.cache;
    let config = Arc::clone(self.config.shared());
    let (path, preferred) = (relative.to_owned(), *preferred);
    let has_fallback = cache.contains(FALLBACK);
    let loaded = crate::rt::spawn_blocking(move || {
      let (key, found) = match config.resolve(&path) {
        Some(found) if found.lacks_slash => return Some(Err(Loaded::Unslashed)),
        Some(found) => (path, found),
        None if has_fallback => return Some(Err(Loaded::Fallback)),
        None => (FALLBACK.to_owned(), config.resolve_fallback()?),
      };
      let (entry, file) = Entry::load(found, config.cache.capacity(), &preferred);
      let readable = !matches!(entry.slots[entry.pick(&preferred).0], Slot::Missing);
      readable.then_some(Ok((key, entry, file)))
    })
    .await??;
    let (key, entry, file) = match loaded {
      Ok(loaded) => loaded,
      Err(other) => return Some(other),
    };
    // Compio streams only files of its own.
    #[cfg(feature = "compio")]
    let file = file.filter(|file| file.is_read() || !crate::rt::on_compio());
    Some(Loaded::Entry(cache.insert(&key, entry), file))
  }

  fn varies(&self) -> bool {
    self.config.precompressed.brotli || self.config.precompressed.gzip
  }

  /// Enabled sidecar encodings, most preferred first.
  fn preferred(&self, headers: &HeaderMap) -> Preferred {
    let mut encodings = [
      ("br", self.config.precompressed.brotli),
      ("gzip", self.config.precompressed.gzip),
    ]
    .map(|(name, enabled)| (name, if enabled { quality(headers, name) } else { 0.0 }));
    if encodings[1].1 > encodings[0].1 {
      encodings.swap(0, 1);
    }
    encodings
  }
}

fn failed(error: std::io::Error) -> Response {
  tracing::debug!(%error, "could not stream static file");
  StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// Relative, so that a prefix cut off before this service stays and `//host` names no host.
fn with_slash(uri: &Uri) -> Response {
  let (_, segment) = uri.path().rsplit_once('/').unwrap_or_default();
  let mut location = format!("./{segment}/");
  if let Some(query) = uri.query() {
    location.push('?');
    location.push_str(query);
  }
  Redirect::permanent(location).into_response()
}

/// `path` with runs of slashes as one: they lead to the same file, which is to be kept once.
fn single_slashes(path: &str) -> Cow<'_, str> {
  if !path.contains("//") {
    return Cow::Borrowed(path);
  }
  let mut last = ' ';
  Cow::Owned(
    path
      .chars()
      .filter(|&next| std::mem::replace(&mut last, next) != '/' || next != '/')
      .collect(),
  )
}

fn quality(headers: &HeaderMap, encoding: &str) -> f32 {
  let mut wildcard = 0.0;
  let mut explicit = None;
  for value in headers
    .get_all(header::ACCEPT_ENCODING)
    .iter()
    .filter_map(|value| value.to_str().ok())
  {
    for entry in value.split(',') {
      let mut parts = entry.split(';');
      let name = parts.next().unwrap_or("").trim();
      let mut quality = 1.0;
      for parameter in parts {
        if let Some((name, value)) = parameter.trim().split_once('=')
          && name.eq_ignore_ascii_case("q")
        {
          quality = value
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|q| (0.0..=1.0).contains(q))
            .unwrap_or(0.0);
        }
      }
      if name.eq_ignore_ascii_case(encoding) {
        explicit = Some(quality);
      } else if name == "*" {
        wildcard = quality;
      }
    }
  }
  explicit.unwrap_or(wildcard)
}
