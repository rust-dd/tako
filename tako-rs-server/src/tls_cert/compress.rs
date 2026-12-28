//! TLS 1.3 certificate compression (RFC 8879): a chain is the largest part of a handshake, and
//! an HTTP/3 server may send only three times what it received until the client has answered.

use std::collections::BTreeMap;
use std::io;
use std::io::Write;
use std::sync::PoisonError;
use std::sync::RwLock;

use rustls::CertificateCompressionAlgorithm;
use rustls::compress::CertCompressor;
use rustls::compress::CompressionFailed;
use rustls::compress::CompressionLevel;

/// Chrome only offers Brotli, Safari only zlib.
pub(super) static COMPRESSORS: [&dyn CertCompressor; 2] = [&BROTLI, &ZLIB];

static BROTLI: Compressor = Compressor {
  algorithm: CertificateCompressionAlgorithm::Brotli,
  compress: brotli,
  kept: RwLock::new(BTreeMap::new()),
};

static ZLIB: Compressor = Compressor {
  algorithm: CertificateCompressionAlgorithm::Zlib,
  compress: zlib,
  kept: RwLock::new(BTreeMap::new()),
};

/// Chains kept compressed for each algorithm; a full map starts over.
const KEPT: usize = 1024;

/// Compresses each chain once. rustls' own cache holds four, behind one lock for all workers.
struct Compressor {
  algorithm: CertificateCompressionAlgorithm,
  compress: fn(&[u8]) -> io::Result<Vec<u8>>,
  kept: RwLock<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl std::fmt::Debug for Compressor {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.algorithm.fmt(f)
  }
}

impl CertCompressor for Compressor {
  fn compress(&self, chain: Vec<u8>, _: CompressionLevel) -> Result<Vec<u8>, CompressionFailed> {
    let kept = self.kept.read().unwrap_or_else(PoisonError::into_inner);
    if let Some(compressed) = kept.get(&chain) {
      return Ok(compressed.clone());
    }
    drop(kept);
    let compressed = (self.compress)(&chain).map_err(|_| CompressionFailed)?;
    let mut kept = self.kept.write().unwrap_or_else(PoisonError::into_inner);
    if kept.len() >= KEPT {
      kept.clear();
    }
    kept.insert(chain, compressed.clone());
    Ok(compressed)
  }

  fn algorithm(&self) -> CertificateCompressionAlgorithm {
    self.algorithm
  }
}

/// Quality 9 takes a quarter of a millisecond; 11 takes ten times that for 3% less.
fn brotli(chain: &[u8]) -> io::Result<Vec<u8>> {
  let mut writer = brotli::CompressorWriter::new(Vec::new(), 4096, 9, 16);
  writer.write_all(chain)?;
  Ok(writer.into_inner())
}

fn zlib(chain: &[u8]) -> io::Result<Vec<u8>> {
  let mut writer = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
  writer.write_all(chain)?;
  writer.finish()
}
