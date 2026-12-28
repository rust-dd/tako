use std::cell::RefCell;
use std::io::Write;

use flate2::Compress;
use flate2::Compression;
use flate2::FlushCompress;
use flate2::Status;
#[cfg(feature = "zstd")]
use zstd::bulk::Compressor;

use super::fast;

/// Gzip member header: deflate, no flags, no mtime, unknown OS.
pub(super) const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];

/// The zlib header of the fastest level: deflate, a 32 KiB window.
pub(super) const FAST_ZLIB_HEADER: [u8; 2] = [0x78, 0x01];

/// A zstd context that grew past this is freed: at the highest levels it takes 100 MiB and more.
#[cfg(feature = "zstd")]
const MAX_KEPT_ZSTD: usize = 4 * 1024 * 1024;

thread_local! {
  // An encoder's state is large; keeping it beats zeroing a new one per response.
  static FAST: RefCell<fast::Encoder> = RefCell::default();
  static RAW_DEFLATE: RefCell<Option<(u32, Compress)>> = const { RefCell::new(None) };
  static ZLIB_DEFLATE: RefCell<Option<(u32, Compress)>> = const { RefCell::new(None) };
  #[cfg(feature = "zstd")]
  static ZSTD: RefCell<Option<(i32, Compressor<'static>)>> = const { RefCell::new(None) };
}

pub(crate) fn compress_gzip(data: &[u8], lvl: u32) -> std::io::Result<Vec<u8>> {
  let mut out = Vec::with_capacity(data.len() / 2 + GZIP_HEADER.len() + 8);
  out.extend_from_slice(&GZIP_HEADER);
  if lvl == 1 {
    FAST.with_borrow_mut(|encoder| encoder.deflate(data, &mut out));
  } else {
    deflate_into(&RAW_DEFLATE, false, data, lvl, &mut out)?;
  }
  let mut crc = flate2::Crc::new();
  crc.update(data);
  out.extend_from_slice(&crc.sum().to_le_bytes());
  // ISIZE is the input length modulo 2^32.
  out.extend_from_slice(&(data.len() as u32).to_le_bytes());
  Ok(out)
}

fn deflate_into(
  cache: &'static std::thread::LocalKey<RefCell<Option<(u32, Compress)>>>,
  zlib_header: bool,
  data: &[u8],
  lvl: u32,
  out: &mut Vec<u8>,
) -> std::io::Result<()> {
  cache.with_borrow_mut(|slot| {
    let compress = match slot {
      Some((level, compress)) if *level == lvl => {
        compress.reset();
        compress
      }
      _ => {
        &mut slot
          .insert((lvl, Compress::new(Compression::new(lvl), zlib_header)))
          .1
      }
    };
    zlib(compress, data, FlushCompress::Finish, out)
  })
}

/// Appends to `out` all that `compress` has to say to `data` and `flush`.
pub(super) fn zlib(
  compress: &mut Compress,
  mut data: &[u8],
  flush: FlushCompress,
  out: &mut Vec<u8>,
) -> std::io::Result<()> {
  loop {
    // With less room than this a sync flush could write its marker twice.
    if out.capacity() - out.len() < 64 {
      out.reserve(out.len().max(256));
    }
    let before = compress.total_in();
    let status = compress.compress_vec(data, out, flush)?;
    data = &data[(compress.total_in() - before) as usize..];
    // Room is left once there is nothing more to write.
    if status == Status::StreamEnd || (data.is_empty() && out.len() < out.capacity()) {
      return Ok(());
    }
  }
}

pub(crate) fn compress_brotli(data: &[u8], lvl: u32) -> std::io::Result<Vec<u8>> {
  // One write with a size hint: fed in small chunks, the encoder allocates its whole window.
  let params = brotli::enc::BrotliEncoderParams {
    quality: lvl as i32,
    lgwin: brotli_window(data.len()),
    size_hint: data.len(),
    ..Default::default()
  };
  let mut encoder = brotli::CompressorWriter::with_params(
    Vec::with_capacity(data.len() / 2),
    data.len().max(4096),
    &params,
  );
  encoder.write_all(data)?;
  Ok(encoder.into_inner())
}

/// Window bits that cover the body, at least 18: the encoder zeroes a ring buffer of this size,
/// and below 18 quality 5 and up switch to a hasher several times slower.
pub(super) fn brotli_window(len: usize) -> i32 {
  let bits = usize::BITS - len.saturating_sub(1).leading_zeros();
  i32::try_from(bits).unwrap_or(22).clamp(18, 22)
}

pub(crate) fn compress_deflate(data: &[u8], lvl: u32) -> std::io::Result<Vec<u8>> {
  let mut out = Vec::with_capacity(data.len() / 2 + 8);
  if lvl == 1 {
    out.extend_from_slice(&FAST_ZLIB_HEADER);
    FAST.with_borrow_mut(|encoder| encoder.deflate(data, &mut out));
    out.extend_from_slice(&fast::adler32(1, data).to_be_bytes());
  } else {
    deflate_into(&ZLIB_DEFLATE, true, data, lvl, &mut out)?;
  }
  Ok(out)
}

#[cfg(feature = "zstd")]
pub(crate) fn compress_zstd(data: &[u8], lvl: i32) -> std::io::Result<Vec<u8>> {
  ZSTD.with_borrow_mut(|slot| {
    let kept = slot.take().filter(|(level, _)| *level == lvl);
    let (_, mut compressor) = match kept {
      Some(kept) => kept,
      None => (lvl, Compressor::new(lvl)?),
    };
    let out = compressor.compress(data)?;
    if compressor.context_mut().sizeof() <= MAX_KEPT_ZSTD {
      *slot = Some((lvl, compressor));
    }
    Ok(out)
  })
}
