//! Encryption as the `cookie` crate writes it: the base64 of a nonce, the value under AES-256-GCM
//! bound to the cookie's name, and the tag. That crate computes AES in software on ARM.

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::AeadInOut;
use aes_gcm::aead::Generate;
use aes_gcm::aead::KeyInit;
use aes_gcm::aead::Nonce;
use aes_gcm::aead::Tag;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use cookie::Key;

const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

fn cipher(key: &Key) -> Aes256Gcm {
  Aes256Gcm::new_from_slice(key.encryption()).expect("the encryption key has 256 bits")
}

pub(super) fn seal(key: &Key, name: &str, value: &str) -> String {
  let nonce = Nonce::<Aes256Gcm>::generate();
  let mut data = Vec::with_capacity(NONCE_LEN + value.len() + TAG_LEN);
  data.extend_from_slice(&nonce);
  data.extend_from_slice(value.as_bytes());
  let tag = cipher(key)
    .encrypt_inout_detached(&nonce, name.as_bytes(), data[NONCE_LEN..].as_mut().into())
    .expect("AES-GCM takes 64 GiB");
  data.extend_from_slice(&tag);
  STANDARD.encode(data)
}

/// The value in `sealed`, if `key` encrypted it for the cookie `name`.
pub(super) fn open(key: &Key, name: &str, sealed: &str) -> Option<String> {
  let mut data = STANDARD.decode(sealed).ok()?;
  let (nonce, rest) = data.split_first_chunk_mut::<NONCE_LEN>()?;
  let (value, tag) = rest.split_last_chunk_mut::<TAG_LEN>()?;
  cipher(key)
    .decrypt_inout_detached(
      &Nonce::<Aes256Gcm>::from(*nonce),
      name.as_bytes(),
      value.into(),
      &Tag::<Aes256Gcm>::from(*tag),
    )
    .ok()?;
  data.truncate(data.len() - TAG_LEN);
  data.drain(..NONCE_LEN);
  String::from_utf8(data).ok()
}
