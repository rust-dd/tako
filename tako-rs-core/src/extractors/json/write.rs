//! The serializer behind the [`Json`](super::Json) responder: the bytes `serde_json::to_writer`
//! writes, a member's key as one append of constant bytes and strings scanned a word at a time.

use std::fmt;

use serde::Serialize;
use serde::ser;
use serde_json::Error;
use serde_json::ser::CompactFormatter;
use serde_json::ser::Formatter;

mod compound;
mod key;
mod text;

use compound::Compound;
use compound::Shape;
use text::contents;
use text::string;
use text::unsigned;

/// `serde_json`'s struct names for `RawValue` and an arbitrary-precision `Number`, whose one field
/// is their JSON text.
const RAW_TOKENS: [&str; 2] = [
  "$serde_json::private::RawValue",
  "$serde_json::private::Number",
];

pub(crate) fn to_writer<T: ?Sized + Serialize>(out: &mut Vec<u8>, value: &T) -> Result<(), Error> {
  value.serialize(Writer(out))
}

/// Writes into a `Vec`, which cannot fail.
fn infallible(result: std::io::Result<()>) {
  debug_assert!(result.is_ok());
}

/// Escapes `Display` output as it is written, for `collect_str`.
struct Escaping<'a>(&'a mut Vec<u8>);

impl fmt::Write for Escaping<'_> {
  fn write_str(&mut self, s: &str) -> fmt::Result {
    contents(self.0, s);
    Ok(())
  }
}

fn display<T: ?Sized + fmt::Display>(out: &mut Vec<u8>, value: &T) -> Result<(), Error> {
  out.push(b'"');
  fmt::write(&mut Escaping(out), format_args!("{value}")).map_err(ser::Error::custom)?;
  out.push(b'"');
  Ok(())
}

pub(crate) struct Writer<'a>(&'a mut Vec<u8>);

impl<'a> ser::Serializer for Writer<'a> {
  type Ok = ();
  type Error = Error;
  type SerializeSeq = Compound<'a>;
  type SerializeTuple = Compound<'a>;
  type SerializeTupleStruct = Compound<'a>;
  type SerializeTupleVariant = Compound<'a>;
  type SerializeMap = Compound<'a>;
  type SerializeStruct = Compound<'a>;
  type SerializeStructVariant = Compound<'a>;

  #[inline]
  fn serialize_bool(self, v: bool) -> Result<(), Error> {
    if v {
      self.0.extend_from_slice(b"true");
    } else {
      self.0.extend_from_slice(b"false");
    }
    Ok(())
  }

  #[inline]
  fn serialize_i8(self, v: i8) -> Result<(), Error> {
    self.serialize_i64(v.into())
  }

  #[inline]
  fn serialize_i16(self, v: i16) -> Result<(), Error> {
    self.serialize_i64(v.into())
  }

  #[inline]
  fn serialize_i32(self, v: i32) -> Result<(), Error> {
    self.serialize_i64(v.into())
  }

  #[inline]
  fn serialize_i64(self, v: i64) -> Result<(), Error> {
    if v < 0 {
      self.0.push(b'-');
    }
    unsigned(self.0, v.unsigned_abs());
    Ok(())
  }

  #[inline]
  fn serialize_i128(self, v: i128) -> Result<(), Error> {
    infallible(CompactFormatter.write_i128(self.0, v));
    Ok(())
  }

  #[inline]
  fn serialize_u8(self, v: u8) -> Result<(), Error> {
    self.serialize_u64(v.into())
  }

  #[inline]
  fn serialize_u16(self, v: u16) -> Result<(), Error> {
    self.serialize_u64(v.into())
  }

  #[inline]
  fn serialize_u32(self, v: u32) -> Result<(), Error> {
    self.serialize_u64(v.into())
  }

  #[inline]
  fn serialize_u64(self, v: u64) -> Result<(), Error> {
    unsigned(self.0, v);
    Ok(())
  }

  #[inline]
  fn serialize_u128(self, v: u128) -> Result<(), Error> {
    infallible(CompactFormatter.write_u128(self.0, v));
    Ok(())
  }

  #[inline]
  fn serialize_f32(self, v: f32) -> Result<(), Error> {
    if v.is_finite() {
      infallible(CompactFormatter.write_f32(self.0, v));
    } else {
      self.0.extend_from_slice(b"null");
    }
    Ok(())
  }

  #[inline]
  fn serialize_f64(self, v: f64) -> Result<(), Error> {
    if v.is_finite() {
      infallible(CompactFormatter.write_f64(self.0, v));
    } else {
      self.0.extend_from_slice(b"null");
    }
    Ok(())
  }

  #[inline]
  fn serialize_char(self, v: char) -> Result<(), Error> {
    self.serialize_str(v.encode_utf8(&mut [0; 4]))
  }

  #[inline]
  fn serialize_str(self, v: &str) -> Result<(), Error> {
    string(self.0, v);
    Ok(())
  }

  #[inline]
  fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
    infallible(CompactFormatter.write_byte_array(self.0, v));
    Ok(())
  }

  #[inline]
  fn serialize_none(self) -> Result<(), Error> {
    self.serialize_unit()
  }

  #[inline]
  fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Error> {
    value.serialize(self)
  }

  #[inline]
  fn serialize_unit(self) -> Result<(), Error> {
    self.0.extend_from_slice(b"null");
    Ok(())
  }

  #[inline]
  fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
    self.serialize_unit()
  }

  #[inline]
  fn serialize_unit_variant(
    self,
    _name: &'static str,
    _index: u32,
    variant: &'static str,
  ) -> Result<(), Error> {
    self.serialize_str(variant)
  }

  #[inline]
  fn serialize_newtype_struct<T: ?Sized + Serialize>(
    self,
    _name: &'static str,
    value: &T,
  ) -> Result<(), Error> {
    value.serialize(self)
  }

  #[inline]
  fn serialize_newtype_variant<T: ?Sized + Serialize>(
    self,
    _name: &'static str,
    _index: u32,
    variant: &'static str,
    value: &T,
  ) -> Result<(), Error> {
    self.0.push(b'{');
    string(self.0, variant);
    self.0.push(b':');
    value.serialize(Writer(self.0))?;
    self.0.push(b'}');
    Ok(())
  }

  #[inline]
  fn serialize_seq(self, _len: Option<usize>) -> Result<Compound<'a>, Error> {
    Ok(Compound::open(self.0, Shape::Array))
  }

  #[inline]
  fn serialize_tuple(self, _len: usize) -> Result<Compound<'a>, Error> {
    Ok(Compound::open(self.0, Shape::Array))
  }

  #[inline]
  fn serialize_tuple_struct(self, _name: &'static str, _len: usize) -> Result<Compound<'a>, Error> {
    Ok(Compound::open(self.0, Shape::Array))
  }

  #[inline]
  fn serialize_tuple_variant(
    self,
    _name: &'static str,
    _index: u32,
    variant: &'static str,
    _len: usize,
  ) -> Result<Compound<'a>, Error> {
    Ok(Compound::variant(self.0, variant, Shape::VariantArray))
  }

  #[inline]
  fn serialize_map(self, _len: Option<usize>) -> Result<Compound<'a>, Error> {
    Ok(Compound::open(self.0, Shape::Object))
  }

  #[inline]
  fn serialize_struct(self, name: &'static str, _len: usize) -> Result<Compound<'a>, Error> {
    if RAW_TOKENS.contains(&name) {
      return Ok(Compound::open(self.0, Shape::Raw));
    }
    Ok(Compound::open(self.0, Shape::Object))
  }

  #[inline]
  fn serialize_struct_variant(
    self,
    _name: &'static str,
    _index: u32,
    variant: &'static str,
    _len: usize,
  ) -> Result<Compound<'a>, Error> {
    Ok(Compound::variant(self.0, variant, Shape::VariantObject))
  }

  #[inline]
  fn collect_str<T: ?Sized + fmt::Display>(self, value: &T) -> Result<(), Error> {
    display(self.0, value)
  }
}
