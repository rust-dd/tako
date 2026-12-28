//! Query strings without `%` or `+`, whose parts need no decoding, deserialized straight from
//! the borrowed string; others go through `serde_urlencoded`, which this matches.

use serde::Deserialize;
use serde::de;
use serde::de::Error as _;
use serde::de::IntoDeserializer;
use serde::de::Visitor;
use serde::de::value::Error;
use serde::de::value::MapDeserializer;
use serde::forward_to_deserialize_any;

pub(super) fn from_str<'de, T: Deserialize<'de>>(query: &'de str) -> Result<T, Error> {
  if query.bytes().any(|byte| byte == b'%' || byte == b'+') {
    return serde_urlencoded::from_str(query);
  }
  T::deserialize(Query(query))
}

/// The `name=value` pairs between `&`s, skipping empty ones, as `form_urlencoded` splits them.
fn pairs(query: &str) -> MapDeserializer<'_, impl Iterator<Item = (Part<'_>, Part<'_>)>, Error> {
  MapDeserializer::new(
    query
      .split('&')
      .filter(|pair| !pair.is_empty())
      .map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (Part(name), Part(value))
      }),
  )
}

struct Query<'de>(&'de str);

impl<'de> de::Deserializer<'de> for Query<'de> {
  type Error = Error;

  fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    self.deserialize_map(visitor)
  }

  fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    visitor.visit_map(pairs(self.0))
  }

  fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    visitor.visit_seq(pairs(self.0))
  }

  fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    pairs(self.0).end()?;
    visitor.visit_unit()
  }

  forward_to_deserialize_any! {
    bool u8 u16 u32 u64 i8 i16 i32 i64 f32 f64 char str string option bytes byte_buf
    unit_struct newtype_struct tuple_struct struct identifier tuple enum ignored_any
  }
}

struct Part<'de>(&'de str);

impl<'de> IntoDeserializer<'de> for Part<'de> {
  type Deserializer = Self;

  fn into_deserializer(self) -> Self {
    self
  }
}

macro_rules! parsed {
  ($($ty:ident => $method:ident => $visit:ident,)*) => {
    $(
      fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.0.parse::<$ty>() {
          Ok(value) => visitor.$visit(value),
          Err(error) => Err(Error::custom(error)),
        }
      }
    )*
  };
}

impl<'de> de::Deserializer<'de> for Part<'de> {
  type Error = Error;

  fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    visitor.visit_borrowed_str(self.0)
  }

  fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    visitor.visit_some(self)
  }

  fn deserialize_enum<V: Visitor<'de>>(
    self,
    _name: &'static str,
    _variants: &'static [&'static str],
    visitor: V,
  ) -> Result<V::Value, Error> {
    visitor.visit_enum(self)
  }

  fn deserialize_newtype_struct<V: Visitor<'de>>(
    self,
    _name: &'static str,
    visitor: V,
  ) -> Result<V::Value, Error> {
    visitor.visit_newtype_struct(self)
  }

  forward_to_deserialize_any! {
    char str string unit bytes byte_buf unit_struct tuple_struct struct identifier tuple
    ignored_any seq map
  }

  parsed! {
    bool => deserialize_bool => visit_bool,
    u8 => deserialize_u8 => visit_u8,
    u16 => deserialize_u16 => visit_u16,
    u32 => deserialize_u32 => visit_u32,
    u64 => deserialize_u64 => visit_u64,
    i8 => deserialize_i8 => visit_i8,
    i16 => deserialize_i16 => visit_i16,
    i32 => deserialize_i32 => visit_i32,
    i64 => deserialize_i64 => visit_i64,
    f32 => deserialize_f32 => visit_f32,
    f64 => deserialize_f64 => visit_f64,
  }
}

impl<'de> de::EnumAccess<'de> for Part<'de> {
  type Error = Error;
  type Variant = UnitOnly;

  fn variant_seed<V: de::DeserializeSeed<'de>>(
    self,
    seed: V,
  ) -> Result<(V::Value, UnitOnly), Error> {
    let variant = seed.deserialize(IntoDeserializer::<Error>::into_deserializer(self.0))?;
    Ok((variant, UnitOnly))
  }
}

/// An enum in a query string is a bare variant name.
struct UnitOnly;

impl<'de> de::VariantAccess<'de> for UnitOnly {
  type Error = Error;

  fn unit_variant(self) -> Result<(), Error> {
    Ok(())
  }

  fn newtype_variant_seed<T: de::DeserializeSeed<'de>>(self, _seed: T) -> Result<T::Value, Error> {
    Err(Error::custom("expected unit variant"))
  }

  fn tuple_variant<V: Visitor<'de>>(self, _len: usize, _visitor: V) -> Result<V::Value, Error> {
    Err(Error::custom("expected unit variant"))
  }

  fn struct_variant<V: Visitor<'de>>(
    self,
    _fields: &'static [&'static str],
    _visitor: V,
  ) -> Result<V::Value, Error> {
    Err(Error::custom("expected unit variant"))
  }
}
