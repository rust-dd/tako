use std::io;
use std::path::Path;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use bytes::Bytes;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header;

use super::OpenFile;
use super::conditional::evaluate_conditional;
use super::date::format_http_date;
use super::etag::weak_etag_from_metadata;
use super::range::RequestedRange;
use super::range::requested_range;
use super::range::unsatisfiable;
use crate::body::TakoBody;
use crate::types::Response;

/// Size, validators and type of one version of a file.
pub(crate) struct FileMeta {
  pub(crate) size: u64,
  pub(crate) modified: Option<SystemTime>,
  etag: Option<(String, HeaderValue)>,
  last_modified: Option<HeaderValue>,
  content_type: HeaderValue,
}

impl FileMeta {
  pub(crate) fn new(
    size: u64,
    modified: Option<SystemTime>,
    original: &Path,
    encoding: Option<&str>,
  ) -> Self {
    let etag = modified.map(|modified| {
      let mut etag = weak_etag_from_metadata(size, modified);
      if let Some(encoding) = encoding {
        etag.pop();
        etag.push('-');
        etag.push_str(encoding);
        etag.push('"');
      }
      let value = HeaderValue::from_str(&etag).expect("ETag is visible ASCII");
      (etag, value)
    });
    let last_modified = modified
      .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
      .map(|ts| {
        HeaderValue::from_str(&format_http_date(ts.as_secs())).expect("HTTP date is visible ASCII")
      });
    let content_type = HeaderValue::from_static(
      mime_guess::from_path(original)
        .first_raw()
        .unwrap_or("application/octet-stream"),
    );
    Self {
      size,
      modified,
      etag,
      last_modified,
      content_type,
    }
  }

  /// A copy whose header values have counts of their own, for one thread to clone.
  pub(crate) fn thread_copy(&self) -> Self {
    let copy = |value: &HeaderValue| {
      HeaderValue::from_bytes(value.as_bytes()).unwrap_or_else(|_| value.clone())
    };
    Self {
      size: self.size,
      modified: self.modified,
      etag: (self.etag.as_ref()).map(|(etag, value)| (etag.clone(), copy(value))),
      last_modified: self.last_modified.as_ref().map(copy),
      content_type: self.content_type.clone(),
    }
  }
}

/// Where the bytes of a response come from.
pub(crate) enum Contents {
  File(OpenFile),
  Memory(Bytes),
}

pub(crate) async fn serve(
  file: OpenFile,
  original: &Path,
  encoding: Option<&'static str>,
  vary: bool,
  cache_control: Option<&HeaderValue>,
  request: &http::request::Parts,
) -> io::Result<Response> {
  let meta = FileMeta::new(file.size, file.modified, original, encoding);
  respond(
    &meta,
    Contents::File(file),
    encoding,
    vary,
    cache_control,
    request,
  )
  .await
}

pub(crate) async fn respond(
  meta: &FileMeta,
  contents: Contents,
  encoding: Option<&'static str>,
  vary: bool,
  cache_control: Option<&HeaderValue>,
  request: &http::request::Parts,
) -> io::Result<Response> {
  let etag = meta.etag.as_ref().map(|(etag, _)| etag.as_str());
  let mut response =
    if let Some(response) = evaluate_conditional(&request.headers, etag, meta.modified) {
      response
    } else {
      let range = if request.method == Method::GET {
        requested_range(&request.headers, meta.size, etag)
      } else {
        RequestedRange::Full
      };
      let (start, length, status) = match range {
        RequestedRange::Unsatisfiable => return Ok(unsatisfiable(meta.size)),
        RequestedRange::Full => (0, meta.size, StatusCode::OK),
        RequestedRange::Partial { start, length } => (start, length, StatusCode::PARTIAL_CONTENT),
      };
      let mut response = Response::new(TakoBody::empty());
      *response.status_mut() = status;
      response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, length.into());
      response
        .headers_mut()
        .insert(header::CONTENT_TYPE, meta.content_type.clone());
      if status == StatusCode::PARTIAL_CONTENT {
        response.headers_mut().insert(
          header::CONTENT_RANGE,
          format!(
            "bytes {start}-{}/{total}",
            start + length - 1,
            total = meta.size
          )
          .parse()
          .unwrap(),
        );
      }
      if request.method != Method::HEAD {
        *response.body_mut() = match contents {
          Contents::File(file) => file.into_body(start, length).await?,
          Contents::Memory(bytes) => {
            TakoBody::from(bytes.slice(start as usize..(start + length) as usize))
          }
        };
      }
      response
    };
  let headers = response.headers_mut();
  headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
  if let Some((_, etag)) = &meta.etag {
    headers.insert(header::ETAG, etag.clone());
  }
  if let Some(modified) = &meta.last_modified {
    headers.insert(header::LAST_MODIFIED, modified.clone());
  }
  if let Some(encoding) = encoding {
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
  }
  if vary {
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
  }
  if let Some(cache_control) = cache_control {
    headers.insert(header::CACHE_CONTROL, cache_control.clone());
  }
  Ok(response)
}

pub(crate) fn method_error(request: &http::request::Parts) -> Option<Response> {
  if matches!(request.method, Method::GET | Method::HEAD) {
    return None;
  }
  Some(
    http::Response::builder()
      .status(StatusCode::METHOD_NOT_ALLOWED)
      .header(header::ALLOW, "GET, HEAD")
      .body(TakoBody::empty())
      .unwrap(),
  )
}
