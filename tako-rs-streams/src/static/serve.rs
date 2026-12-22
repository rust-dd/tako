use std::path::PathBuf;
use std::sync::Arc;

use http::HeaderMap;
use http::StatusCode;
use http::header;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::cache::Entry;
use super::cache::FileCache;
use super::cache::Slot;
use super::dir::ServeDir;
use crate::file_io::OpenFile;
use crate::file_io::response;
use crate::file_io::response::Contents;

impl ServeDir {
  /// Serves GET and HEAD, percent-decoding the path before checking it; other methods get 405.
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
    let preferred = self.preferred(&parts.headers);

    if let Some(cache) = &self.config.cache
      && let Some(entry) = cache.get(relative)
    {
      if let Some(response) = self.respond(&entry, &preferred, &parts, true).await {
        return response;
      }
      cache.remove(relative);
    }
    match self.load(relative).await {
      Some(entry) => self
        .respond(&entry, &preferred, &parts, false)
        .await
        .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response()),
      None => StatusCode::NOT_FOUND.into_response(),
    }
  }

  /// `None` when a cached entry no longer matches the disk.
  async fn respond(
    &self,
    entry: &Entry,
    preferred: &[(&'static str, f32); 2],
    parts: &http::request::Parts,
    cached: bool,
  ) -> Option<Response> {
    let (slot, encoding) = entry.pick(preferred);
    let vary = self.config.precompressed.brotli || self.config.precompressed.gzip;
    let cache_control = self.config.cache_control.as_ref();
    let result = match slot {
      Slot::Memory(variant) => {
        if cached && !variant.is_fresh() {
          return None;
        }
        let contents = Contents::Memory(variant.bytes.clone());
        response::respond(
          &variant.meta,
          contents,
          encoding,
          vary,
          cache_control,
          parts,
        )
        .await
      }
      Slot::Disk(path) => {
        let Some(file) = open(path.clone()).await else {
          return (!cached).then(|| StatusCode::NOT_FOUND.into_response());
        };
        response::serve(file, &entry.original, encoding, vary, cache_control, parts).await
      }
      Slot::Missing => return (!cached).then(|| StatusCode::NOT_FOUND.into_response()),
    };
    Some(result.unwrap_or_else(|error| {
      tracing::debug!(%error, "could not stream static file");
      StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }))
  }

  /// Resolves `relative` on a blocking thread; the entry is cached unless it is the fallback.
  async fn load(&self, relative: &str) -> Option<Arc<Entry>> {
    let config = Arc::clone(&self.config);
    let key = relative.to_owned();
    let read_limit = config.cache.as_ref().map_or(0, FileCache::read_limit);
    let (entry, fallback) = blocking(move || {
      let resolved = config.resolve(&key)?;
      Some((
        Entry::load(resolved.target, resolved.sidecars, read_limit),
        resolved.fallback,
      ))
    })
    .await??;
    Some(match &self.config.cache {
      Some(cache) if !fallback => cache.insert(relative, entry),
      _ => Arc::new(entry),
    })
  }

  /// Enabled sidecar encodings, most preferred first.
  fn preferred(&self, headers: &HeaderMap) -> [(&'static str, f32); 2] {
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

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
  #[cfg(not(feature = "compio"))]
  return tokio::task::spawn_blocking(work).await.ok();
  #[cfg(feature = "compio")]
  return send_wrapper::SendWrapper::new(compio::runtime::spawn_blocking(work))
    .await
    .ok();
}

async fn open(path: PathBuf) -> Option<OpenFile> {
  #[cfg(not(feature = "compio"))]
  return blocking(move || OpenFile::open_blocking(&path).ok())
    .await
    .flatten();
  #[cfg(feature = "compio")]
  return OpenFile::open(&path).await.ok();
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
