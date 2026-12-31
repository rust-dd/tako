//! `Accept-Language` parsing with RFC 9110 quality values.

use http::StatusCode;
use http::header::ACCEPT_LANGUAGE;
use http::request::Parts;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::FromRequestParts;
use tako_rs_core::extractors::Ready;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Request;

/// One `Accept-Language` entry.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct LanguagePreference {
  /// The language tag as the client sent it, such as `en-US`.
  pub language: String,
  /// In 0.0..=1.0; 1.0 when the entry has no `q`.
  pub quality: f32,
}

/// The parsed `Accept-Language` header; a missing or malformed header rejects with 400.
#[derive(Debug, Clone)]
pub struct AcceptLanguage {
  /// Highest quality first; equal qualities keep header order.
  pub languages: Vec<LanguagePreference>,
}

/// Rejection of [`AcceptLanguage`].
#[derive(Debug)]
#[non_exhaustive]
pub enum AcceptLanguageError {
  MissingHeader,
  /// The header value is not visible ASCII.
  InvalidHeader,
  /// A `q` value is not a number in 0.0..=1.0.
  ParseError(String),
}

impl std::fmt::Display for AcceptLanguageError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::MissingHeader => f.write_str("Missing Accept-Language header"),
      Self::InvalidHeader => f.write_str("Invalid Accept-Language header"),
      Self::ParseError(error) => write!(f, "Failed to parse Accept-Language header: {error}"),
    }
  }
}

impl std::error::Error for AcceptLanguageError {}

impl Responder for AcceptLanguageError {
  fn into_response(self) -> tako_rs_core::types::Response {
    tako_rs_core::responder::FrameworkGenerated::mark(
      (StatusCode::BAD_REQUEST, self.to_string()).into_response(),
    )
  }
}

impl AcceptLanguage {
  /// An empty preference list.
  pub fn new() -> Self {
    Self {
      languages: Vec::new(),
    }
  }

  /// The highest-quality language; ties go to the earliest.
  pub fn preferred(&self) -> Option<&LanguagePreference> {
    self.languages.first()
  }

  /// All preferences, best first.
  pub fn preferences(&self) -> &[LanguagePreference] {
    &self.languages
  }

  /// Whether `language` is listed, compared exactly; an entry with `q=0` still counts.
  pub fn accepts(&self, language: &str) -> bool {
    self.languages.iter().any(|pref| pref.language == language)
  }

  fn extract_from_headers(headers: &http::HeaderMap) -> Result<Self, AcceptLanguageError> {
    if !headers.contains_key(ACCEPT_LANGUAGE) {
      return Err(AcceptLanguageError::MissingHeader);
    }
    let mut found = Self::new();
    for line in headers.get_all(ACCEPT_LANGUAGE) {
      let line = line.to_str();
      found.add(line.map_err(|_| AcceptLanguageError::InvalidHeader)?)?;
    }
    Ok(found)
  }

  /// Parses a header value; a `q` outside 0.0..=1.0 is an error.
  pub fn parse_accept_language(header_value: &str) -> Result<Self, AcceptLanguageError> {
    let mut found = Self::new();
    found.add(header_value)?;
    Ok(found)
  }

  fn add(&mut self, line: &str) -> Result<(), AcceptLanguageError> {
    for entry in line.split(',') {
      let mut fields = entry.split(';').map(str::trim);
      let Some(language) = fields.next().filter(|language| !language.is_empty()) else {
        continue;
      };
      let quality = fields
        .filter_map(|field| field.split_once('='))
        .find(|(name, _)| name.eq_ignore_ascii_case("q"))
        .map_or(Ok(1.0), |(_, value)| quality(value))?;
      self.languages.push(LanguagePreference {
        language: language.to_owned(),
        quality,
      });
    }
    // Stable, so equal qualities keep header order.
    (self.languages).sort_by(|a, b| b.quality.total_cmp(&a.quality));
    Ok(())
  }
}

fn quality(value: &str) -> Result<f32, AcceptLanguageError> {
  let quality = value.parse::<f32>().map_err(|error| {
    AcceptLanguageError::ParseError(format!("Invalid quality value '{value}': {error}"))
  })?;
  if !(0.0..=1.0).contains(&quality) {
    return Err(AcceptLanguageError::ParseError(format!(
      "Quality value must be between 0.0 and 1.0, got: {quality}"
    )));
  }
  Ok(quality)
}

impl Default for AcceptLanguage {
  fn default() -> Self {
    Self::new()
  }
}

impl<'a> FromRequest<'a> for AcceptLanguage {
  type Error = AcceptLanguageError;
  const ENTRIES: Entries = Entries::NONE;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Self::extract_from_headers(req.headers()))
  }
}

impl<'a> FromRequestParts<'a> for AcceptLanguage {
  type Error = AcceptLanguageError;
  const ENTRIES: Entries = Entries::NONE;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Self::extract_from_headers(&parts.headers))
  }
}
