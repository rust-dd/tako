use bytes::Bytes;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::header::TE;
use http::uri::Authority;
use http::uri::PathAndQuery;
use http::uri::Scheme;

use crate::names;

/// Bytes RFC 7541, RFC 9113 and RFC 9114 charge per field on top of its name and value.
const OVERHEAD: usize = 32;

const CONNECTION_SPECIFIC: [&[u8]; 5] = [
  b"connection",
  b"keep-alive",
  b"proxy-connection",
  b"transfer-encoding",
  b"upgrade",
];

/// A field name, checked and parsed once however many fields refer to it.
#[derive(Debug, Clone)]
pub(crate) enum Name {
  Method,
  Scheme,
  Authority,
  Path,
  Protocol,
  Header(HeaderName),
  /// Valid here, but not for `http`; holds its length.
  Unparsable(usize),
  /// Not a name a request may use; holds its length.
  Malformed(usize),
}

impl Name {
  pub(crate) fn parse(name: &[u8]) -> Self {
    match name {
      b":method" => return Self::Method,
      b":scheme" => return Self::Scheme,
      b":authority" => return Self::Authority,
      b":path" => return Self::Path,
      b":protocol" => return Self::Protocol,
      _ => {}
    }
    let refused = name
      .iter()
      .filter(|&&b| b <= 0x20 || b.is_ascii_uppercase() || b >= 0x7f || b == b':');
    let malformed = name.is_empty() || refused.count() > 0 || CONNECTION_SPECIFIC.contains(&name);
    if malformed {
      return Self::Malformed(name.len());
    }
    let header = names::Name::new(name).header();
    header.map_or(Self::Unparsable(name.len()), Self::Header)
  }

  fn len(&self) -> usize {
    match self {
      Self::Method => ":method".len(),
      Self::Scheme => ":scheme".len(),
      Self::Authority => ":authority".len(),
      Self::Path => ":path".len(),
      Self::Protocol => ":protocol".len(),
      Self::Header(name) => name.as_str().len(),
      Self::Unparsable(len) | Self::Malformed(len) => *len,
    }
  }
}

/// A field as a request holds it, so one a table repeats is checked and parsed only once.
#[derive(Debug, Clone)]
pub(crate) enum Field {
  Method(Method),
  Scheme {
    scheme: Scheme,
    /// `http` or `https`, in any case.
    http: bool,
  },
  Authority(Authority),
  Path {
    path: PathAndQuery,
    /// Its first byte as it was sent; the parsed form has no fragment.
    first: u8,
  },
  Protocol(Bytes),
  Header(HeaderName, HeaderValue),
  /// The name is; the value would do.
  Unparsable(usize),
  /// The name or the value is; later fields may still refer to the name.
  Malformed(Name),
}

impl Field {
  fn parse(name: Name, value: Bytes) -> Self {
    if !is_value(&value) {
      return Self::Malformed(name);
    }
    let parsed = match name {
      Name::Method => Method::from_bytes(&value).ok().map(Self::Method),
      Name::Scheme => {
        let is = |web: &[u8]| value.eq_ignore_ascii_case(web);
        let http = is(b"http") || is(b"https");
        let scheme = Scheme::try_from(&value[..]).ok();
        scheme.map(|scheme| Self::Scheme { scheme, http })
      }
      Name::Authority => Authority::from_maybe_shared(value)
        .ok()
        .map(Self::Authority),
      Name::Path => match value.first() {
        None => None,
        Some(b'*') if value.len() > 1 => None,
        Some(&first) => {
          let path = PathAndQuery::from_maybe_shared(value).ok();
          path.map(|path| Self::Path { path, first })
        }
      },
      Name::Protocol => Some(Self::Protocol(value)),
      Name::Header(name) if name != TE || &value[..] == b"trailers" => {
        // SAFETY: `is_value` refuses every byte that `HeaderValue` does.
        let value = unsafe { HeaderValue::from_maybe_shared_unchecked(value) };
        return Self::Header(name, value);
      }
      Name::Unparsable(len) => Some(Self::Unparsable(len)),
      Name::Header(_) | Name::Malformed(_) => None,
    };
    parsed.unwrap_or(Self::Malformed(name))
  }

  fn name(&self) -> Name {
    match self {
      Self::Method(_) => Name::Method,
      Self::Scheme { .. } => Name::Scheme,
      Self::Authority(_) => Name::Authority,
      Self::Path { .. } => Name::Path,
      Self::Protocol(_) => Name::Protocol,
      Self::Header(name, _) => Name::Header(name.clone()),
      Self::Unparsable(len) => Name::Unparsable(*len),
      Self::Malformed(name) => name.clone(),
    }
  }
}

/// Both RFCs forbid NUL, CR and LF in a value; RFC 9110's field-vchar rules out every other
/// control byte but HTAB, and DEL.
fn is_value(value: &[u8]) -> bool {
  let edge = |b: Option<&u8>| matches!(b, Some(b' ' | b'\t'));
  // Counting, unlike looking for the first one, takes 16 bytes at a time.
  let controls = value
    .iter()
    .filter(|&&b| (b < 0x20 && b != b'\t') || b == 0x7f);
  controls.count() == 0 && !edge(value.first()) && !edge(value.last())
}

/// A field of a table or a field section, with its size.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
  pub(crate) field: Field,
  pub(crate) size: usize,
}

impl Entry {
  pub(crate) fn new(name: Name, value: Bytes) -> Self {
    let size = name.len() + value.len() + OVERHEAD;
    let field = Field::parse(name, value);
    Self { field, size }
  }

  pub(crate) fn parse_all(table: &[(&[u8], &'static [u8])]) -> Vec<Self> {
    let parse =
      |&(name, value): &(&[u8], _)| Self::new(Name::parse(name), Bytes::from_static(value));
    table.iter().map(parse).collect()
  }

  pub(crate) fn name(&self) -> Name {
    self.field.name()
  }
}
