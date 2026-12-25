//! Object keys, written as `serde_json` writes them, and the text of `serde_json`'s raw values.

use std::fmt;

use serde::Serialize;
use serde::ser;
use serde::ser::Impossible;
use serde_json::Error;
use serde_json::ser::CompactFormatter;
use serde_json::ser::Formatter;

use super::infallible;
use super::text::string;

fn not_a_string() -> Error {
  ser::Error::custom("key must be a string")
}

/// A map key: a string, or a number, bool or char written as one. With `raw`, the JSON text
/// of a raw value, which `serde_json`'s types always hand over as a string.
pub(super) struct Key<'a> {
  pub(super) out: &'a mut Vec<u8>,
  pub(super) raw: bool,
}

impl Key<'_> {
  fn quoted(self, write: impl FnOnce(&mut Vec<u8>) -> std::io::Result<()>) {
    self.out.push(b'"');
    infallible(write(self.out));
    self.out.push(b'"');
  }
}

impl ser::Serializer for Key<'_> {
  type Ok = ();
  type Error = Error;
  type SerializeSeq = Impossible<(), Error>;
  type SerializeTuple = Impossible<(), Error>;
  type SerializeTupleStruct = Impossible<(), Error>;
  type SerializeTupleVariant = Impossible<(), Error>;
  type SerializeMap = Impossible<(), Error>;
  type SerializeStruct = Impossible<(), Error>;
  type SerializeStructVariant = Impossible<(), Error>;

  fn serialize_bool(self, v: bool) -> Result<(), Error> {
    self.quoted(|out| CompactFormatter.write_bool(out, v));
    Ok(())
  }

  fn serialize_i8(self, v: i8) -> Result<(), Error> {
    self.serialize_i64(v.into())
  }

  fn serialize_i16(self, v: i16) -> Result<(), Error> {
    self.serialize_i64(v.into())
  }

  fn serialize_i32(self, v: i32) -> Result<(), Error> {
    self.serialize_i64(v.into())
  }

  fn serialize_i64(self, v: i64) -> Result<(), Error> {
    self.quoted(|out| CompactFormatter.write_i64(out, v));
    Ok(())
  }

  fn serialize_i128(self, v: i128) -> Result<(), Error> {
    self.quoted(|out| CompactFormatter.write_i128(out, v));
    Ok(())
  }

  fn serialize_u8(self, v: u8) -> Result<(), Error> {
    self.serialize_u64(v.into())
  }

  fn serialize_u16(self, v: u16) -> Result<(), Error> {
    self.serialize_u64(v.into())
  }

  fn serialize_u32(self, v: u32) -> Result<(), Error> {
    self.serialize_u64(v.into())
  }

  fn serialize_u64(self, v: u64) -> Result<(), Error> {
    self.quoted(|out| CompactFormatter.write_u64(out, v));
    Ok(())
  }

  fn serialize_u128(self, v: u128) -> Result<(), Error> {
    self.quoted(|out| CompactFormatter.write_u128(out, v));
    Ok(())
  }

  fn serialize_f32(self, v: f32) -> Result<(), Error> {
    if !v.is_finite() {
      return Err(ser::Error::custom(
        "float key must be finite (got NaN or +/-inf)",
      ));
    }
    self.quoted(|out| CompactFormatter.write_f32(out, v));
    Ok(())
  }

  fn serialize_f64(self, v: f64) -> Result<(), Error> {
    if !v.is_finite() {
      return Err(ser::Error::custom(
        "float key must be finite (got NaN or +/-inf)",
      ));
    }
    self.quoted(|out| CompactFormatter.write_f64(out, v));
    Ok(())
  }

  fn serialize_char(self, v: char) -> Result<(), Error> {
    self.serialize_str(v.encode_utf8(&mut [0; 4]))
  }

  fn serialize_str(self, v: &str) -> Result<(), Error> {
    if self.raw {
      self.out.extend_from_slice(v.as_bytes());
    } else {
      string(self.out, v);
    }
    Ok(())
  }

  fn serialize_bytes(self, _v: &[u8]) -> Result<(), Error> {
    Err(not_a_string())
  }

  fn serialize_none(self) -> Result<(), Error> {
    Err(not_a_string())
  }

  fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Error> {
    value.serialize(self)
  }

  fn serialize_unit(self) -> Result<(), Error> {
    Err(not_a_string())
  }

  fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
    Err(not_a_string())
  }

  fn serialize_unit_variant(
    self,
    _name: &'static str,
    _index: u32,
    variant: &'static str,
  ) -> Result<(), Error> {
    self.serialize_str(variant)
  }

  fn serialize_newtype_struct<T: ?Sized + Serialize>(
    self,
    _name: &'static str,
    value: &T,
  ) -> Result<(), Error> {
    value.serialize(self)
  }

  fn serialize_newtype_variant<T: ?Sized + Serialize>(
    self,
    _name: &'static str,
    _index: u32,
    _variant: &'static str,
    _value: &T,
  ) -> Result<(), Error> {
    Err(not_a_string())
  }

  fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
    Err(not_a_string())
  }

  fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Error> {
    Err(not_a_string())
  }

  fn serialize_tuple_struct(
    self,
    _name: &'static str,
    _len: usize,
  ) -> Result<Self::SerializeTupleStruct, Error> {
    Err(not_a_string())
  }

  fn serialize_tuple_variant(
    self,
    _name: &'static str,
    _index: u32,
    _variant: &'static str,
    _len: usize,
  ) -> Result<Self::SerializeTupleVariant, Error> {
    Err(not_a_string())
  }

  fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
    Err(not_a_string())
  }

  fn serialize_struct(
    self,
    _name: &'static str,
    _len: usize,
  ) -> Result<Self::SerializeStruct, Error> {
    Err(not_a_string())
  }

  fn serialize_struct_variant(
    self,
    _name: &'static str,
    _index: u32,
    _variant: &'static str,
    _len: usize,
  ) -> Result<Self::SerializeStructVariant, Error> {
    Err(not_a_string())
  }

  fn collect_str<T: ?Sized + fmt::Display>(self, value: &T) -> Result<(), Error> {
    super::display(self.out, value)
  }
}
