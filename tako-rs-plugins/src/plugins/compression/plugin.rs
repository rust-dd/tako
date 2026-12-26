use std::sync::Arc;

use anyhow::Result;
use bytes::Bytes;
use http::HeaderValue;
use http::header::ACCEPT_RANGES;
use http::header::CONTENT_ENCODING;
use http::header::CONTENT_LENGTH;
use http::header::VARY;
use http_body::Body;
use http_body::Frame;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::plugins::TakoPlugin;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;
use thread_local::ThreadLocal;

use super::brotli_stream::stream_brotli;
use super::config::Config;
use super::deflate_stream::stream_deflate;
use super::encoder::compress_brotli;
use super::encoder::compress_deflate;
use super::encoder::compress_gzip;
#[cfg(feature = "zstd")]
use super::encoder::compress_zstd;
use super::encoding::Encoding;
use super::fields;
use super::gzip_stream::stream_gzip;
#[cfg(feature = "zstd")]
use super::zstd_stream::stream_zstd;

/// # Examples
///
/// ```rust
/// use tako::plugins::compression::{CompressionPlugin, CompressionBuilder};
/// use tako::plugins::TakoPlugin;
/// use tako::router::Router;
///
/// // Use default settings
/// let compression = CompressionPlugin::default();
/// let mut router = Router::new();
/// router.plugin(compression);
///
/// // Custom configuration
/// let custom = CompressionBuilder::new()
///     .enable_gzip(true)
///     .enable_brotli(true)
///     .min_size(2048)
///     .build();
/// router.plugin(custom);
/// ```
#[derive(Clone, Default)]
#[doc(alias = "compression")]
#[doc(alias = "gzip")]
#[doc(alias = "brotli")]
#[doc(alias = "deflate")]
pub struct CompressionPlugin {
  pub(crate) cfg: Config,
}

impl<M: Mode> TakoPlugin<M> for CompressionPlugin {
  fn name(&self) -> &'static str {
    "CompressionPlugin"
  }

  fn setup(&self, router: &Router<M>) -> Result<()> {
    router.hook(CompressionLayer {
      cfg: self.cfg.clone(),
      per_thread: ThreadLocal::new(),
    });
    Ok(())
  }
}

/// The hook a [`CompressionPlugin`] registers.
pub struct CompressionLayer {
  cfg: Config,
  /// A compressing response holds its thread's copy, so no count is shared between threads.
  per_thread: ThreadLocal<Arc<Config>>,
}

impl<M: Mode> Hook<M> for CompressionLayer {
  /// The coding the request accepts, and whether it carries credentials.
  type Carry = (Option<Encoding>, bool);

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<Self::Carry, Response> {
    Ok(fields::request(req.headers(), &self.cfg))
  }

  fn after(&self, (chosen, authenticated): Self::Carry, mut resp: Response) -> After<M> {
    if self.cfg.stream {
      compress_stream(&mut resp, &self.cfg, chosen, authenticated);
      return After::Ready(resp);
    }
    let Some((enc, len)) = buffered_encoding(&mut resp, &self.cfg, chosen, authenticated) else {
      return After::Ready(resp);
    };
    if len < self.cfg.blocking_threshold as u64 {
      match std::mem::take(resp.body_mut()).into_owned() {
        Ok(data) => return After::Ready(compress_in_memory(resp, data, enc, &self.cfg)),
        Err(mut body) => match body.take_buffered() {
          Some(data) => return After::Ready(compress_in_memory(resp, data, enc, &self.cfg)),
          None => *resp.body_mut() = body,
        },
      }
    }
    let cfg = Arc::clone(self.per_thread.get_or(|| Arc::new(self.cfg.clone())));
    After::later(compress_buffered(resp, enc, cfg))
  }
}

/// The encoding to compress a buffered `resp` with and the length of its body, after marking an
/// eligible one as varying by `Accept-Encoding`.
fn buffered_encoding(
  resp: &mut Response,
  cfg: &Config,
  chosen: Option<Encoding>,
  authenticated: bool,
) -> Option<(Encoding, u64)> {
  let verdict = fields::response(resp, cfg, authenticated).filter(|v| !v.event_stream)?;
  // Open-ended bodies must keep yielding frames without waiting for stream completion.
  let len = resp.body().size_hint().exact()?;
  // Eligible from here on, so caches must key on `Accept-Encoding` even when none applies.
  if !verdict.varies {
    vary_by_accept_encoding(resp);
  }
  let enc = chosen.filter(|_| len >= cfg.min_size as u64)?;
  Some((enc, len))
}

fn compress_in_memory<B>(mut resp: Response, data: B, enc: Encoding, cfg: &Config) -> Response
where
  B: AsRef<[u8]> + Into<TakoBody>,
{
  match compress_buffer(data.as_ref(), enc, cfg) {
    Some(compressed) => encoded(&mut resp, TakoBody::from(compressed), enc),
    None => unencoded(&mut resp, data.into(), enc),
  }
  resp
}

async fn compress_buffered(mut resp: Response, enc: Encoding, cfg: Arc<Config>) -> Response {
  let body = std::mem::replace(resp.body_mut(), TakoBody::empty());
  let (body_bytes, trailers) = match super::frames::collect_buffered(body).await {
    Ok(collected) => collected,
    Err(error) => {
      tracing::warn!(%error, "compression middleware: response body failed");
      resp.headers_mut().remove(CONTENT_ENCODING);
      resp.headers_mut().remove(CONTENT_LENGTH);
      *resp.body_mut() =
        TakoBody::from_try_stream(futures_util::stream::once(std::future::ready(Err::<
          Frame<Bytes>,
          _,
        >(
          error
        ))));
      return resp;
    }
  };
  if body_bytes.len() < cfg.min_size {
    *resp.body_mut() = super::frames::buffered(body_bytes, trailers);
    return resp;
  }

  let compressed = if body_bytes.len() >= cfg.blocking_threshold {
    let input = body_bytes.clone();
    tako_rs_core::rt::spawn_blocking(move || compress_buffer(&input, enc, &cfg))
      .await
      .flatten()
  } else {
    compress_buffer(&body_bytes, enc, &cfg)
  };
  match compressed {
    Some(buf) => encoded(
      &mut resp,
      super::frames::buffered(Bytes::from(buf), trailers),
      enc,
    ),
    None => unencoded(
      &mut resp,
      super::frames::buffered(body_bytes, trailers),
      enc,
    ),
  }
  resp
}

fn encoded(resp: &mut Response, body: TakoBody, enc: Encoding) {
  *resp.body_mut() = body;
  let headers = resp.headers_mut();
  headers.insert(CONTENT_ENCODING, HeaderValue::from_static(enc.as_str()));
  headers.remove(CONTENT_LENGTH);
  headers.remove(ACCEPT_RANGES);
}

/// Gives the response back the `body` it had, as compressing that failed.
fn unencoded(resp: &mut Response, body: TakoBody, enc: Encoding) {
  tracing::warn!(
    encoding = enc.as_str(),
    "compression failed; serving identity"
  );
  *resp.body_mut() = body;
  resp.headers_mut().remove(CONTENT_ENCODING);
}

fn compress_buffer(body: &[u8], encoding: Encoding, cfg: &Config) -> Option<Vec<u8>> {
  match encoding {
    Encoding::Gzip => compress_gzip(body, cfg.gzip_level).ok(),
    Encoding::Brotli => compress_brotli(body, cfg.brotli_level).ok(),
    Encoding::Deflate => compress_deflate(body, cfg.deflate_level).ok(),
    #[cfg(feature = "zstd")]
    Encoding::Zstd => compress_zstd(body, cfg.zstd_level).ok(),
  }
}

fn compress_stream(
  resp: &mut Response,
  cfg: &Config,
  chosen: Option<Encoding>,
  authenticated: bool,
) {
  let Some(verdict) = fields::response(resp, cfg, authenticated) else {
    return;
  };
  if !verdict.varies {
    vary_by_accept_encoding(resp);
  }

  if let Some(len) = resp
    .headers()
    .get(CONTENT_LENGTH)
    .and_then(|v| v.to_str().ok())
    .and_then(|v| v.parse::<usize>().ok())
    && len < cfg.min_size
  {
    return;
  }

  if let Some(enc) = chosen {
    let body = std::mem::replace(resp.body_mut(), TakoBody::empty());
    let new_body = match enc {
      Encoding::Gzip => stream_gzip(body, cfg.gzip_level),
      Encoding::Brotli => stream_brotli(body, cfg.brotli_level),
      Encoding::Deflate => stream_deflate(body, cfg.deflate_level),
      #[cfg(feature = "zstd")]
      Encoding::Zstd => stream_zstd(body, cfg.zstd_level),
    };
    encoded(resp, new_body, enc);
  }
}

fn vary_by_accept_encoding(resp: &mut Response) {
  resp
    .headers_mut()
    .append(VARY, HeaderValue::from_static("Accept-Encoding"));
}
