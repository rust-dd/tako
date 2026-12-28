//! `application/x-www-form-urlencoded` text, of queries and forms, as serde data. It reads the same
//! values as `serde_urlencoded`, but decodes a part in one pass and hands an owned one on as it is.

use std::borrow::Cow;

use serde::Deserialize;
use serde::de;
use serde::de::Error as _;
use serde::de::IntoDeserializer;
use serde::de::Visitor;
use serde::de::value::Error;
use serde::de::value::MapDeserializer;
use serde::forward_to_deserialize_any;

pub(crate) fn from_str<'de, T: Deserialize<'de>>(text: &'de str) -> Result<T, Error> {
  // Most text has nothing to decode, and is read faster by code that knows it.
  if text.bytes().any(|byte| matches!(byte, b'%' | b'+')) {
    T::deserialize(Pairs(text, decode))
  } else {
    T::deserialize(Pairs(text, |part: &'de str| part))
  }
}

/// A name or a value: a `&str` that needs no decoding, or a decoded `Cow`.
trait Text<'de>: AsRef<str> + IntoDeserializer<'de, Error> {
  fn visit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error>;
}

impl<'de> Text<'de> for &'de str {
  fn visit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    visitor.visit_borrowed_str(self)
  }
}

impl<'de> Text<'de> for Cow<'de, str> {
  fn visit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    match self {
      Cow::Borrowed(text) => visitor.visit_borrowed_str(text),
      Cow::Owned(text) => visitor.visit_string(text),
    }
  }
}

/// `part` with `+` as a space and percent escapes resolved, invalid UTF-8 being replaced.
pub(crate) fn decode(part: &str) -> Cow<'_, str> {
  let Some(first) = part.bytes().position(|byte| matches!(byte, b'%' | b'+')) else {
    return Cow::Borrowed(part);
  };
  let bytes = part.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  out.extend_from_slice(&bytes[..first]);
  let mut at = first;
  while let Some(&byte) = bytes.get(at) {
    at += 1;
    out.push(match byte {
      b'+' => b' ',
      b'%' => match escaped(&bytes[at..]) {
        Some(byte) => {
          at += 2;
          byte
        }
        None => b'%',
      },
      byte => byte,
    });
  }
  Cow::Owned(match String::from_utf8(out) {
    Ok(text) => text,
    Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
  })
}

fn escaped(rest: &[u8]) -> Option<u8> {
  let [high, low] = *rest.first_chunk::<2>()?;
  let digit = |byte: u8| char::from(byte).to_digit(16);
  Some((digit(high)? << 4 | digit(low)?) as u8)
}

/// The `name=value` pairs between `&`s, and what makes a part of them a [`Text`].
struct Pairs<'de, F>(&'de str, F);

impl<'de, T: Text<'de>, F: Fn(&'de str) -> T> Pairs<'de, F> {
  /// All pairs but empty ones.
  fn pairs(self) -> MapDeserializer<'de, impl Iterator<Item = (Part<T>, Part<T>)>, Error> {
    let Self(text, read) = self;
    let pairs = text.split('&').filter(|pair| !pair.is_empty());
    MapDeserializer::new(pairs.map(move |pair| {
      let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
      (Part(read(name)), Part(read(value)))
    }))
  }
}

impl<'de, T: Text<'de>, F: Fn(&'de str) -> T> de::Deserializer<'de> for Pairs<'de, F> {
  type Error = Error;

  fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    self.deserialize_map(visitor)
  }

  fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    visitor.visit_map(self.pairs())
  }

  fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    visitor.visit_seq(self.pairs())
  }

  fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    self.pairs().end()?;
    visitor.visit_unit()
  }

  forward_to_deserialize_any! {
    bool u8 u16 u32 u64 i8 i16 i32 i64 f32 f64 char str string option bytes byte_buf
    unit_struct newtype_struct tuple_struct struct identifier tuple enum ignored_any
  }
}

struct Part<T>(T);

impl<'de, T: Text<'de>> IntoDeserializer<'de> for Part<T> {
  type Deserializer = Self;

  fn into_deserializer(self) -> Self {
    self
  }
}

macro_rules! parsed {
  ($($ty:ident => $method:ident => $visit:ident,)*) => {
    $(
      fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.0.as_ref().parse::<$ty>() {
          Ok(value) => visitor.$visit(value),
          Err(error) => Err(Error::custom(error)),
        }
      }
    )*
  };
}

impl<'de, T: Text<'de>> de::Deserializer<'de> for Part<T> {
  type Error = Error;

  fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    self.0.visit(visitor)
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

impl<'de, T: Text<'de>> de::EnumAccess<'de> for Part<T> {
  type Error = Error;
  type Variant = UnitOnly;

  fn variant_seed<V: de::DeserializeSeed<'de>>(
    self,
    seed: V,
  ) -> Result<(V::Value, UnitOnly), Error> {
    let variant = seed.deserialize(self.0.into_deserializer())?;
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
