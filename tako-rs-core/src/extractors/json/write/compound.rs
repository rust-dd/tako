//! Arrays, objects and variants as `serde_json` lays them out.

use serde::Serialize;
use serde::ser;
use serde_json::Error;

use super::Writer;
use super::key;
use super::text::any_escape;
use super::text::string;

/// The longest member name written as one append of constant bytes.
const NAME_MAX: usize = 24;

/// What a [`Compound`] writes around its members.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
  Array,
  Object,
  /// A variant's members inside `{"variant":` and `}`.
  VariantArray,
  VariantObject,
  /// The JSON text of a raw value, written as it is.
  Raw,
}

/// An array, object or the text of a raw value being written.
pub(crate) struct Compound<'a> {
  out: &'a mut Vec<u8>,
  first: bool,
  shape: Shape,
}

impl<'a> Compound<'a> {
  #[inline]
  pub(super) fn open(out: &'a mut Vec<u8>, shape: Shape) -> Self {
    match shape {
      Shape::Array => out.push(b'['),
      Shape::Object => out.push(b'{'),
      Shape::VariantArray | Shape::VariantObject | Shape::Raw => {}
    }
    Self {
      out,
      first: true,
      shape,
    }
  }

  /// Opens `{"variant":` and the array or object inside it.
  pub(super) fn variant(out: &'a mut Vec<u8>, variant: &str, shape: Shape) -> Self {
    out.push(b'{');
    string(out, variant);
    out.push(b':');
    out.push(if shape == Shape::VariantArray {
      b'['
    } else {
      b'{'
    });
    Self::open(out, shape)
  }

  #[inline]
  fn comma(&mut self) {
    if !std::mem::take(&mut self.first) {
      self.out.push(b',');
    }
  }

  #[inline]
  fn element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
    self.comma();
    value.serialize(Writer(self.out))
  }

  /// Inlined, so a derived struct's constant field names are checked and copied at compile
  /// time.
  #[allow(
    clippy::inline_always,
    reason = "measured: 1.75 against 1.16 us per arena response"
  )]
  #[inline(always)]
  fn field<T: ?Sized + Serialize>(&mut self, name: &str, value: &T) -> Result<(), Error> {
    if self.shape == Shape::Raw {
      return value.serialize(key::Key {
        out: self.out,
        raw: true,
      });
    }
    let first = std::mem::take(&mut self.first);
    let n = name.len();
    if n <= NAME_MAX && !any_escape(name.as_bytes()) {
      // One append of constant bytes: `,"name":` folds at compile time.
      let mut key = [0; NAME_MAX + 4];
      key[0] = b',';
      key[1] = b'"';
      key[2..2 + n].copy_from_slice(name.as_bytes());
      key[2 + n] = b'"';
      key[3 + n] = b':';
      self.out.extend_from_slice(&key[usize::from(first)..4 + n]);
    } else {
      if !first {
        self.out.push(b',');
      }
      string(self.out, name);
      self.out.push(b':');
    }
    value.serialize(Writer(self.out))
  }

  #[inline]
  fn close(self) {
    match self.shape {
      Shape::Array => self.out.push(b']'),
      Shape::Object => self.out.push(b'}'),
      Shape::VariantArray => self.out.extend_from_slice(b"]}"),
      Shape::VariantObject => self.out.extend_from_slice(b"}}"),
      Shape::Raw => {}
    }
  }
}

impl ser::SerializeSeq for Compound<'_> {
  type Ok = ();
  type Error = Error;

  #[inline]
  fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
    self.element(value)
  }

  #[inline]
  fn end(self) -> Result<(), Error> {
    self.close();
    Ok(())
  }
}

impl ser::SerializeTuple for Compound<'_> {
  type Ok = ();
  type Error = Error;

  #[inline]
  fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
    self.element(value)
  }

  #[inline]
  fn end(self) -> Result<(), Error> {
    self.close();
    Ok(())
  }
}

impl ser::SerializeTupleStruct for Compound<'_> {
  type Ok = ();
  type Error = Error;

  #[inline]
  fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
    self.element(value)
  }

  #[inline]
  fn end(self) -> Result<(), Error> {
    self.close();
    Ok(())
  }
}

impl ser::SerializeTupleVariant for Compound<'_> {
  type Ok = ();
  type Error = Error;

  #[inline]
  fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
    self.element(value)
  }

  #[inline]
  fn end(self) -> Result<(), Error> {
    self.close();
    Ok(())
  }
}

impl ser::SerializeMap for Compound<'_> {
  type Ok = ();
  type Error = Error;

  #[inline]
  fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Error> {
    self.comma();
    key.serialize(key::Key {
      out: self.out,
      raw: false,
    })
  }

  #[inline]
  fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
    self.out.push(b':');
    value.serialize(Writer(self.out))
  }

  #[inline]
  fn end(self) -> Result<(), Error> {
    self.close();
    Ok(())
  }
}

impl ser::SerializeStruct for Compound<'_> {
  type Ok = ();
  type Error = Error;

  #[allow(
    clippy::inline_always,
    reason = "the field name must reach `field` as a constant"
  )]
  #[inline(always)]
  fn serialize_field<T: ?Sized + Serialize>(
    &mut self,
    name: &'static str,
    value: &T,
  ) -> Result<(), Error> {
    self.field(name, value)
  }

  #[inline]
  fn end(self) -> Result<(), Error> {
    self.close();
    Ok(())
  }
}

impl ser::SerializeStructVariant for Compound<'_> {
  type Ok = ();
  type Error = Error;

  #[allow(
    clippy::inline_always,
    reason = "the field name must reach `field` as a constant"
  )]
  #[inline(always)]
  fn serialize_field<T: ?Sized + Serialize>(
    &mut self,
    name: &'static str,
    value: &T,
  ) -> Result<(), Error> {
    self.field(name, value)
  }

  #[inline]
  fn end(self) -> Result<(), Error> {
    self.close();
    Ok(())
  }
}
