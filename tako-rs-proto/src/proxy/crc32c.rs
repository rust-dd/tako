//! CRC32C (Castagnoli), the checksum a PROXY v2 `PP2_TYPE_CRC32C` TLV carries.

/// Reflected Castagnoli polynomial.
const POLYNOMIAL: u32 = 0x82F6_3B78;

const TABLE: [u32; 256] = {
  let mut table = [0u32; 256];
  let mut index = 0;
  while index < 256 {
    let mut crc = index as u32;
    let mut bit = 0;
    while bit < 8 {
      crc = if crc & 1 == 1 {
        (crc >> 1) ^ POLYNOMIAL
      } else {
        crc >> 1
      };
      bit += 1;
    }
    table[index] = crc;
    index += 1;
  }
  table
};

/// The checksum of `parts` laid end to end.
pub(super) fn checksum<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> u32 {
  let crc = parts.into_iter().flatten().fold(!0u32, |crc, &byte| {
    TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8)
  });
  !crc
}
