use serde::Serialize;
use serde::ser;
use serde::ser::Serializer;
use serde_json::Error;
use serde_json::Value;
use serde_json::value;

use super::Content;
use super::Object;
use super::is_private;

/// Packs the bytes of a file and of the structs around it; `serde_json` writes everything else.
pub(super) struct Packing;

type Json<T> = Result<T, Error>;

macro_rules! scalars {
  ($($method:ident($ty:ty))*) => {
    $(fn $method(self, value: $ty) -> Json<Content> {
      value::Serializer.$method(value).map(Content::Json)
    })*
  };
}

impl Serializer for Packing {
  type Ok = Content;
  type Error = Error;
  type SerializeSeq = Plain<<value::Serializer as Serializer>::SerializeSeq>;
  type SerializeTuple = Plain<<value::Serializer as Serializer>::SerializeTuple>;
  type SerializeTupleStruct = Plain<<value::Serializer as Serializer>::SerializeTupleStruct>;
  type SerializeTupleVariant = Plain<<value::Serializer as Serializer>::SerializeTupleVariant>;
  type SerializeMap = Plain<<value::Serializer as Serializer>::SerializeMap>;
  type SerializeStruct = Struct;
  type SerializeStructVariant = Plain<<value::Serializer as Serializer>::SerializeStructVariant>;

  scalars! {
    serialize_bool(bool)
    serialize_i8(i8)
    serialize_i16(i16)
    serialize_i32(i32)
    serialize_i64(i64)
    serialize_i128(i128)
    serialize_u8(u8)
    serialize_u16(u16)
    serialize_u32(u32)
    serialize_u64(u64)
    serialize_u128(u128)
    serialize_f32(f32)
    serialize_f64(f64)
    serialize_char(char)
    serialize_str(&str)
    serialize_unit_struct(&'static str)
  }

  fn serialize_bytes(self, bytes: &[u8]) -> Json<Content> {
    Ok(Content::Bytes(bytes.to_vec()))
  }

  fn serialize_none(self) -> Json<Content> {
    value::Serializer.serialize_none().map(Content::Json)
  }

  fn serialize_unit(self) -> Json<Content> {
    value::Serializer.serialize_unit().map(Content::Json)
  }

  fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Json<Content> {
    value.serialize(self)
  }

  fn serialize_newtype_struct<T: ?Sized + Serialize>(
    self,
    _: &'static str,
    value: &T,
  ) -> Json<Content> {
    value.serialize(self)
  }

  fn serialize_unit_variant(
    self,
    name: &'static str,
    index: u32,
    variant: &'static str,
  ) -> Json<Content> {
    value::Serializer
      .serialize_unit_variant(name, index, variant)
      .map(Content::Json)
  }

  fn serialize_newtype_variant<T: ?Sized + Serialize>(
    self,
    name: &'static str,
    index: u32,
    variant: &'static str,
    value: &T,
  ) -> Json<Content> {
    value::Serializer
      .serialize_newtype_variant(name, index, variant, value)
      .map(Content::Json)
  }

  fn serialize_seq(self, len: Option<usize>) -> Json<Self::SerializeSeq> {
    value::Serializer.serialize_seq(len).map(Plain)
  }

  fn serialize_tuple(self, len: usize) -> Json<Self::SerializeTuple> {
    value::Serializer.serialize_tuple(len).map(Plain)
  }

  fn serialize_tuple_struct(
    self,
    name: &'static str,
    len: usize,
  ) -> Json<Self::SerializeTupleStruct> {
    value::Serializer
      .serialize_tuple_struct(name, len)
      .map(Plain)
  }

  fn serialize_tuple_variant(
    self,
    name: &'static str,
    index: u32,
    variant: &'static str,
    len: usize,
  ) -> Json<Self::SerializeTupleVariant> {
    value::Serializer
      .serialize_tuple_variant(name, index, variant, len)
      .map(Plain)
  }

  fn serialize_map(self, len: Option<usize>) -> Json<Self::SerializeMap> {
    value::Serializer.serialize_map(len).map(Plain)
  }

  fn serialize_struct(self, name: &'static str, len: usize) -> Json<Struct> {
    if is_private(name) {
      value::Serializer
        .serialize_struct(name, len)
        .map(Struct::Json)
    } else {
      Ok(Struct::Packed(Object::default()))
    }
  }

  fn serialize_struct_variant(
    self,
    name: &'static str,
    index: u32,
    variant: &'static str,
    len: usize,
  ) -> Json<Self::SerializeStructVariant> {
    value::Serializer
      .serialize_struct_variant(name, index, variant, len)
      .map(Plain)
  }
}

pub(super) enum Struct {
  Packed(Object),
  Json(<value::Serializer as Serializer>::SerializeStruct),
}

impl ser::SerializeStruct for Struct {
  type Ok = Content;
  type Error = Error;

  fn serialize_field<T: ?Sized + Serialize>(&mut self, key: &'static str, value: &T) -> Json<()> {
    match self {
      Self::Packed(object) => object.insert(key.to_owned(), value.serialize(Packing)?),
      Self::Json(json) => json.serialize_field(key, value)?,
    }
    Ok(())
  }

  fn end(self) -> Json<Content> {
    match self {
      Self::Packed(object) => Ok(object.into()),
      Self::Json(json) => json.end().map(Content::Json),
    }
  }
}

pub(super) struct Plain<S>(S);

macro_rules! plain {
  ($($name:ident { $($method:ident($($key:ident: $ty:ty)?))* })*) => {
    $(impl<S: ser::$name<Ok = Value, Error = Error>> ser::$name for Plain<S> {
      type Ok = Content;
      type Error = Error;

      $(fn $method<T: ?Sized + Serialize>(&mut self, $($key: $ty,)? value: &T) -> Json<()> {
        self.0.$method($($key,)? value)
      })*

      fn end(self) -> Json<Content> {
        self.0.end().map(Content::Json)
      }
    })*
  };
}

plain! {
  SerializeSeq { serialize_element() }
  SerializeTuple { serialize_element() }
  SerializeTupleStruct { serialize_field() }
  SerializeTupleVariant { serialize_field() }
  SerializeMap { serialize_key() serialize_value() }
  SerializeStructVariant { serialize_field(key: &'static str) }
}
