//! Signatures as the `cookie` crate writes them: the base64 of the value's HMAC-SHA256, then the
//! value. That crate computes SHA-256 in software on ARM.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use cookie::Key;
use hmac::Hmac;
use hmac::KeyInit;
use hmac::Mac;
use sha2::Sha256;

const DIGEST_LEN: usize = 44;

fn mac(key: &Key, value: &str) -> Hmac<Sha256> {
  let mut mac = Hmac::<Sha256>::new_from_slice(key.signing()).expect("HMAC takes any key");
  mac.update(value.as_bytes());
  mac
}

pub(super) fn sign(key: &Key, value: &str) -> String {
  let mut signed = String::with_capacity(DIGEST_LEN + value.len());
  STANDARD.encode_string(mac(key, value).finalize().into_bytes(), &mut signed);
  signed.push_str(value);
  signed
}

/// The value in `signed`, if its signature is that of `key`.
pub(super) fn verify<'a>(key: &Key, signed: &'a str) -> Option<&'a str> {
  let (digest, value) = signed.split_at_checked(DIGEST_LEN)?;
  let mut bytes = [0; DIGEST_LEN / 4 * 3];
  let len = STANDARD.decode_slice(digest, &mut bytes).ok()?;
  mac(key, value).verify_slice(&bytes[..len]).ok()?;
  Some(value)
}
