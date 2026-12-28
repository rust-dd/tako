//! Reads a JWK set (RFC 7517) into public keys in DER.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

use super::KeysByKid;
use crate::stores::StoreResult;
use crate::stores::VerificationKey;

/// The algorithms an RSA key without an `alg` may be for. The verifier has its own list.
const RSA: [&str; 6] = ["RS256", "RS384", "RS512", "PS256", "PS384", "PS512"];

/// Contents of the DER `AlgorithmIdentifier` for each kind of key.
const RSA_ID: &[u8] = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x01\x05\x00";
const P256_ID: &[u8] =
  b"\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";
const P384_ID: &[u8] = b"\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x05\x2b\x81\x04\x00\x22";
const K256_ID: &[u8] = b"\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x05\x2b\x81\x04\x00\x0a";
const ED25519_ID: &[u8] = b"\x06\x03\x2b\x65\x70";

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;

#[derive(Deserialize)]
struct Document {
  keys: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Jwk {
  kid: Option<String>,
  kty: String,
  alg: Option<String>,
  #[serde(rename = "use")]
  usage: Option<String>,
  key_ops: Option<Vec<String>>,
  crv: Option<String>,
  n: Option<String>,
  e: Option<String>,
  x: Option<String>,
  y: Option<String>,
}

/// Skips keys that cannot verify a token here, as RFC 7517 asks. A set without any other is an
/// error: it would lock everyone out.
pub(super) fn parse(document: &[u8]) -> StoreResult<KeysByKid> {
  let document = serde_json::from_slice::<Document>(document)?;
  let mut keys = KeysByKid::new();
  for value in document.keys {
    let Ok(jwk) = Jwk::deserialize(value) else {
      continue;
    };
    if let Some(kid) = &jwk.kid
      && let Some(found) = jwk.verification_keys()
    {
      keys.entry(kid.clone()).or_default().extend(found);
    }
  }
  if keys.is_empty() {
    return Err("the JWK set has no key with an id that can verify a token".into());
  }
  Ok(keys)
}

impl Jwk {
  /// The key once for each algorithm it can be used with. Never a symmetric one, which is no
  /// secret any more once it is in a published set.
  fn verification_keys(&self) -> Option<Vec<VerificationKey>> {
    let signs = self.usage.as_ref().is_none_or(|usage| usage == "sig");
    let verifies = (self.key_ops.as_ref()).is_none_or(|ops| ops.iter().any(|op| op == "verify"));
    if !signs || !verifies {
      return None;
    }
    let (algorithms, der) = match (self.kty.as_str(), self.crv.as_deref()) {
      ("RSA", _) => (&RSA[..], self.rsa()?),
      ("EC", Some("P-256")) => (&["ES256"][..], self.point(P256_ID, 32)?),
      ("EC", Some("P-384")) => (&["ES384"][..], self.point(P384_ID, 48)?),
      ("EC", Some("secp256k1")) => (&["ES256K"][..], self.point(K256_ID, 32)?),
      ("OKP", Some("Ed25519")) => (
        &["EdDSA"][..],
        public_key(ED25519_ID, &bytes(self.x.as_ref())?),
      ),
      _ => return None,
    };
    let named = |algorithm: &&&str| self.alg.as_deref().is_none_or(|alg| alg == **algorithm);
    let keys = algorithms.iter().filter(named);
    Some(
      keys
        .map(|alg| VerificationKey::new(*alg, der.clone()))
        .collect(),
    )
  }

  fn rsa(&self) -> Option<Vec<u8>> {
    let (modulus, exponent) = (
      integer(&bytes(self.n.as_ref())?),
      integer(&bytes(self.e.as_ref())?),
    );
    Some(public_key(RSA_ID, &tlv(SEQUENCE, &[&modulus, &exponent])))
  }

  /// An uncompressed point of a curve with coordinates of `width` bytes.
  fn point(&self, algorithm: &[u8], width: usize) -> Option<Vec<u8>> {
    let mut point = vec![4];
    for coordinate in [self.x.as_ref(), self.y.as_ref()] {
      let coordinate = bytes(coordinate)?;
      if coordinate.len() != width {
        return None;
      }
      point.extend(coordinate);
    }
    Some(public_key(algorithm, &point))
  }
}

fn bytes(field: Option<&String>) -> Option<Vec<u8>> {
  URL_SAFE_NO_PAD.decode(field?).ok()
}

/// A `SubjectPublicKeyInfo`.
fn public_key(algorithm: &[u8], key: &[u8]) -> Vec<u8> {
  let algorithm = tlv(SEQUENCE, &[algorithm]);
  // The first byte counts the unused bits at the end.
  tlv(SEQUENCE, &[&algorithm, &tlv(BIT_STRING, &[&[0], key])])
}

/// A positive integer, without leading zeros except one that keeps the sign.
fn integer(bytes: &[u8]) -> Vec<u8> {
  let start = bytes.iter().position(|&byte| byte != 0);
  let digits = start.map_or(&[0][..], |start| &bytes[start..]);
  let sign = if digits[0] >= 0x80 { &[0][..] } else { &[] };
  tlv(INTEGER, &[sign, digits])
}

fn tlv(tag: u8, contents: &[&[u8]]) -> Vec<u8> {
  let contents = contents.concat();
  let mut out = vec![tag];
  match u8::try_from(contents.len()) {
    Ok(short) if short < 0x80 => out.push(short),
    _ => {
      let length = contents.len().to_be_bytes();
      let length = &length[length.iter().take_while(|&&byte| byte == 0).count()..];
      out.push(0x80 | length.len() as u8);
      out.extend_from_slice(length);
    }
  }
  out.extend(contents);
  out
}
