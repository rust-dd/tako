//! A form between its fields and the target type: what `serde_json::Value` would hold, except
//! that the bytes of a file stay packed instead of becoming one `Value` each.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::iter::Peekable;

use serde::Serialize;
use serde::de::DeserializeSeed;
use serde::de::Deserializer;
use serde::de::Error as _;
use serde::de::IgnoredAny;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;
use serde_json::Error;
use serde_json::Map;
use serde_json::Value;

mod write;

#[derive(Debug)]
pub(super) enum Content {
  Json(Value),
  /// Reads as an array with a number per byte.
  Bytes(Vec<u8>),
  Object(Object),
}

/// Packed values stand beside the map, which holds `null` for them, so that `serde_json` itself
/// orders and reads the keys.
#[derive(Debug, Default)]
pub(super) struct Object {
  json: Map<String, Value>,
  packed: BTreeMap<String, Content>,
}

impl Object {
  /// The last value of a repeated key wins.
  pub(super) fn insert(&mut self, key: String, value: Content) {
    let value = match value {
      Content::Json(value) => {
        self.packed.remove(&key);
        value
      }
      packed => {
        self.packed.insert(key.clone(), packed);
        Value::Null
      }
    };
    self.json.insert(key, value);
  }

  fn into_value(mut self) -> Value {
    for (key, value) in self.packed {
      self.json.insert(key, value.into_value());
    }
    Value::Object(self.json)
  }
}

impl From<Object> for Content {
  fn from(object: Object) -> Self {
    if object.packed.is_empty() {
      Self::Json(Value::Object(object.json))
    } else {
      Self::Object(object)
    }
  }
}

impl Content {
  pub(super) fn of(value: &impl Serialize) -> Result<Self, Error> {
    value.serialize(write::Packing)
  }

  fn into_value(self) -> Value {
    match self {
      Self::Json(value) => value,
      Self::Bytes(bytes) => Value::from(bytes),
      Self::Object(object) => object.into_value(),
    }
  }

  /// For a visitor that takes neither arrays nor objects: `serde_json` rejects those by kind
  /// alone, so an empty one gets the same error.
  fn into_scalar(self) -> Value {
    match self {
      Self::Json(value) => value,
      Self::Bytes(_) => Value::Array(Vec::new()),
      Self::Object(_) => Value::Object(Map::new()),
    }
  }
}

macro_rules! scalars {
  ($($method:ident)*) => {
    $(fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
      self.into_scalar().$method(visitor)
    })*
  };
}

impl<'de> Deserializer<'de> for Content {
  type Error = Error;

  scalars! {
    deserialize_bool deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64
    deserialize_i128 deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64
    deserialize_u128 deserialize_f32 deserialize_f64 deserialize_char deserialize_str
    deserialize_string deserialize_unit deserialize_identifier deserialize_ignored_any
  }

  fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    match self {
      Self::Json(value) => value.deserialize_any(visitor),
      Self::Bytes(bytes) => visit_bytes(bytes, visitor),
      Self::Object(object) => object.visit(visitor),
    }
  }

  fn deserialize_unit_struct<V: Visitor<'de>>(
    self,
    name: &'static str,
    visitor: V,
  ) -> Result<V::Value, Error> {
    self.into_scalar().deserialize_unit_struct(name, visitor)
  }

  fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    match self {
      Self::Json(value) => value.deserialize_option(visitor),
      packed => visitor.visit_some(packed),
    }
  }

  fn deserialize_newtype_struct<V: Visitor<'de>>(
    self,
    name: &'static str,
    visitor: V,
  ) -> Result<V::Value, Error> {
    match self {
      Self::Json(value) => value.deserialize_newtype_struct(name, visitor),
      packed if is_private(name) => (packed.into_value()).deserialize_newtype_struct(name, visitor),
      packed => visitor.visit_newtype_struct(packed),
    }
  }

  fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    match self {
      Self::Bytes(bytes) => visit_bytes(bytes, visitor),
      other => other.into_scalar().deserialize_seq(visitor),
    }
  }

  fn deserialize_tuple<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value, Error> {
    self.deserialize_seq(visitor)
  }

  fn deserialize_tuple_struct<V: Visitor<'de>>(
    self,
    _: &'static str,
    _: usize,
    visitor: V,
  ) -> Result<V::Value, Error> {
    self.deserialize_seq(visitor)
  }

  fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    match self {
      Self::Bytes(bytes) => visit_bytes(bytes, visitor),
      other => other.into_scalar().deserialize_bytes(visitor),
    }
  }

  fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    match self {
      Self::Bytes(bytes) => visitor.visit_byte_buf(bytes),
      other => other.into_scalar().deserialize_byte_buf(visitor),
    }
  }

  fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    match self {
      Self::Object(object) => object.visit(visitor),
      other => other.into_scalar().deserialize_map(visitor),
    }
  }

  fn deserialize_struct<V: Visitor<'de>>(
    self,
    name: &'static str,
    fields: &'static [&'static str],
    visitor: V,
  ) -> Result<V::Value, Error> {
    match self {
      Self::Json(value) => value.deserialize_struct(name, fields, visitor),
      packed => packed.deserialize_any(visitor),
    }
  }

  fn deserialize_enum<V: Visitor<'de>>(
    self,
    name: &'static str,
    variants: &'static [&'static str],
    visitor: V,
  ) -> Result<V::Value, Error> {
    (self.into_value()).deserialize_enum(name, variants, visitor)
  }
}

/// `serde_json` passes raw values and arbitrary-precision numbers under names of its own.
fn is_private(name: &str) -> bool {
  name.starts_with("$serde_json::private::")
}

fn visit_bytes<'de, V: Visitor<'de>>(bytes: Vec<u8>, visitor: V) -> Result<V::Value, Error> {
  let len = bytes.len();
  let mut numbers = Numbers(bytes.into_iter());
  let value = visitor.visit_seq(&mut numbers)?;
  if numbers.0.len() == 0 {
    Ok(value)
  } else {
    Err(Error::invalid_length(len, &"fewer elements in array"))
  }
}

thread_local! {
  /// Set until the next object: the `data` in it is read as bytes, not number by number.
  static WHOLE: Cell<bool> = const { Cell::new(false) };
}

/// Reads a [`BufferedUploadedFile`](super::BufferedUploadedFile), which Serde buffers to try its
/// variants; `data` must reach that buffer as bytes, where any other type gets an array.
pub(super) fn with_whole_data<T>(read: impl FnOnce() -> T) -> T {
  struct Reset;

  impl Drop for Reset {
    fn drop(&mut self) {
      WHOLE.set(false);
    }
  }

  WHOLE.set(true);
  let _reset = Reset;
  read()
}

struct Whole(Vec<u8>);

impl<'de> Deserializer<'de> for Whole {
  type Error = Error;

  fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
    visitor.visit_byte_buf(self.0)
  }

  serde::forward_to_deserialize_any! {
    bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option
    unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier ignored_any
  }
}

struct Numbers(std::vec::IntoIter<u8>);

impl<'de> SeqAccess<'de> for Numbers {
  type Error = Error;

  fn next_element_seed<T: DeserializeSeed<'de>>(
    &mut self,
    seed: T,
  ) -> Result<Option<T::Value>, Error> {
    let byte = self.0.next();
    byte
      .map(|byte| seed.deserialize(Value::from(byte)))
      .transpose()
  }

  fn size_hint(&self) -> Option<usize> {
    Some(self.0.len())
  }
}

impl Object {
  fn visit<'de, V: Visitor<'de>>(mut self, visitor: V) -> Result<V::Value, Error> {
    let whole = WHOLE.take();
    let mut packed = Vec::with_capacity(self.packed.len());
    if !self.packed.is_empty() {
      for (at, key) in self.json.keys().enumerate() {
        packed.extend(self.packed.remove(key).map(|value| Packed {
          at,
          whole: whole && key == "data",
          value,
        }));
      }
    }
    self.json.deserialize_any(Fields {
      inner: visitor,
      read: 0,
      packed: packed.into_iter().peekable(),
    })
  }
}

struct Packed {
  /// Which key of the map it belongs to.
  at: usize,
  whole: bool,
  value: Content,
}

/// Wraps the visitor and then the access that `serde_json` gives it, to put packed values back.
struct Fields<T> {
  inner: T,
  read: usize,
  packed: Peekable<std::vec::IntoIter<Packed>>,
}

impl<'de, V: Visitor<'de>> Visitor<'de> for Fields<V> {
  type Value = V::Value;

  fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.inner.expecting(f)
  }

  fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<V::Value, A::Error> {
    self.inner.visit_map(Fields {
      inner: map,
      read: self.read,
      packed: self.packed,
    })
  }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Fields<A> {
  type Error = A::Error;

  fn next_key_seed<K: DeserializeSeed<'de>>(
    &mut self,
    seed: K,
  ) -> Result<Option<K::Value>, A::Error> {
    self.read += 1;
    self.inner.next_key_seed(seed)
  }

  fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, A::Error> {
    while self
      .packed
      .next_if(|value| value.at + 1 < self.read)
      .is_some()
    {}
    let Some(packed) = self.packed.next_if(|value| value.at + 1 == self.read) else {
      return self.inner.next_value_seed(seed);
    };
    self.inner.next_value::<IgnoredAny>()?;
    let value = match packed.value {
      Content::Bytes(bytes) if packed.whole => seed.deserialize(Whole(bytes)),
      value => seed.deserialize(value),
    };
    value.map_err(A::Error::custom)
  }

  fn size_hint(&self) -> Option<usize> {
    self.inner.size_hint()
  }
}
