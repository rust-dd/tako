//! `OriginalUri`, `Host` and `Scheme`; the last two trust forwarding headers only from a peer
//! listed in a [`UriPartsConfig`].

use std::borrow::Cow;
use std::net::IpAddr;

use http::HeaderMap;
use http::StatusCode;
use http::Uri;
use http::header::FORWARDED;
use http::uri::Authority;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::Ready;
use tako_rs_core::responder::Responder;

use crate::ipaddr::hop_ip;
use crate::ipaddr::peer_ip;
use crate::ipaddr::trusts;

/// Proxies whose forwarding headers `Host` and `Scheme` honor; read from a request extension,
/// else from `Router::with_state`. The default trusts nothing.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct UriPartsConfig {
  pub trusted_proxies: Vec<IpAddr>,
  pub trusted_networks: Vec<ipnet::IpNet>,
  pub forwarded: bool,
}

impl UriPartsConfig {
  pub fn with_trusted_proxy(mut self, ip: IpAddr) -> Self {
    self.trusted_proxies.push(ip);
    self
  }

  pub fn trust_network(mut self, network: ipnet::IpNet) -> Self {
    self.trusted_networks.push(network);
    self
  }

  /// Reads the `host` and `proto` of `Forwarded` (RFC 7239), for proxies that set that header, and
  /// no longer `X-Forwarded-Host` and `X-Forwarded-Proto`.
  pub fn forwarded(mut self) -> Self {
    self.forwarded = true;
    self
  }

  fn is_trusted(&self, ip: IpAddr) -> bool {
    trusts(&self.trusted_proxies, &self.trusted_networks, ip)
  }

  /// `parameter` from the farthest `Forwarded` element that a trusted proxy wrote. An element names
  /// the peer of its writer, so the one before it counts only if that peer is trusted too.
  fn parameter<'h>(&self, headers: &'h HeaderMap, parameter: &str) -> Proxied<'h> {
    let mut elements = Vec::new();
    for value in headers.get_all(FORWARDED) {
      let mut rest = Some(value.to_str().map_err(|_| Malformed)?);
      while let Some(text) = rest {
        let (element, after) = split_forwarded(text, b',').ok_or(Malformed)?;
        elements.push(element);
        rest = after;
      }
    }
    let mut found = None;
    for element in elements.into_iter().rev() {
      let mut rest = Some(element);
      while let Some(text) = rest {
        let (pair, after) = split_forwarded(text, b';').ok_or(Malformed)?;
        rest = after;
        if let Some((name, value)) = pair.trim().split_once('=')
          && name.eq_ignore_ascii_case(parameter)
        {
          found = Some(forwarded_value(value.trim()).ok_or(Malformed)?);
          break;
        }
      }
      if !hop_ip(element.trim()).is_some_and(|ip| self.is_trusted(ip)) {
        break;
      }
    }
    Ok(found)
  }
}

/// A `Forwarded` header that cannot be read.
struct Malformed;

type Proxied<'h> = Result<Option<Cow<'h, str>>, Malformed>;

/// What a trusted peer says: the first value of `header`, or the `Forwarded` `parameter`.
fn proxied<'h>(
  headers: &'h HeaderMap,
  ext: &http::Extensions,
  header: &str,
  parameter: &str,
) -> Proxied<'h> {
  let Some(peer) = peer_ip(ext) else {
    return Ok(None);
  };
  tako_rs_core::state::configured(ext, |cfg: &UriPartsConfig| {
    if !cfg.is_trusted(peer) {
      return Ok(None);
    }
    if cfg.forwarded {
      return cfg.parameter(headers, parameter);
    }
    let value = headers.get(header).and_then(|value| value.to_str().ok());
    Ok(value.and_then(|value| Some(Cow::Borrowed(value.split(',').next()?.trim()))))
  })
  .unwrap_or(Ok(None))
}

pub use tako_rs_core::router_state::OriginalUriMarker;

/// The URI saved at router entry, before middleware or nested dispatch rewrites it;
/// falls back to the request URI when extracted without a router.
pub struct OriginalUri(pub Uri);

tako_rs_core::head_extractor! {
  impl<'a> OriginalUri {
    type Error = std::convert::Infallible;
    const READY: Ready = Ready::Always;
    |head| {
      let saved = head.extensions.get::<OriginalUriMarker>();
      Ok(Self(saved.map_or(head.uri, |saved| &saved.0).clone()))
    }
  }
}

/// The `Host` header or the URI authority, unless a proxy in [`UriPartsConfig`] names another host.
/// Missing, malformed or conflicting values reject with 400, also behind a trusted proxy.
pub struct Host(pub String);

#[derive(Debug)]
pub struct HostMissing;

impl HostMissing {
  const MESSAGE: &'static str = "request has no valid, unambiguous host";
}

impl std::fmt::Display for HostMissing {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(Self::MESSAGE)
  }
}

impl std::error::Error for HostMissing {}

impl Responder for HostMissing {
  fn into_response(self) -> tako_rs_core::types::Response {
    tako_rs_core::responder::FrameworkGenerated::mark(
      (StatusCode::BAD_REQUEST, Self::MESSAGE).into_response(),
    )
  }
}

fn extract_host(headers: &HeaderMap, uri: &Uri, ext: &http::Extensions) -> Option<String> {
  let mut hosts = headers.get_all(http::header::HOST).iter();
  let host = match hosts.next() {
    Some(value) => Some(valid_authority(value.to_str().ok()?)?),
    None => None,
  };
  if hosts.next().is_some() {
    return None;
  }
  let authority = match uri.authority() {
    Some(value) => Some(valid_authority(value.as_str())?),
    None => None,
  };
  if let (Some(host), Some(authority)) = (&host, &authority) {
    let default_port = match uri.scheme_str() {
      Some("https") => Some(443),
      Some("http") => Some(80),
      _ => None,
    };
    if !host.host().eq_ignore_ascii_case(authority.host())
      || host.port_u16().or(default_port) != authority.port_u16().or(default_port)
    {
      return None;
    }
  }
  match proxied(headers, ext, "x-forwarded-host", "host").ok()? {
    Some(host) => valid_authority(&host),
    None => host.or(authority),
  }
  .map(|authority| authority.to_string())
}

fn split_forwarded(value: &str, separator: u8) -> Option<(&str, Option<&str>)> {
  let mut quoted = false;
  let mut escaped = false;
  for (index, byte) in value.bytes().enumerate() {
    if escaped {
      escaped = false;
    } else if quoted && byte == b'\\' {
      escaped = true;
    } else if byte == b'"' {
      quoted = !quoted;
    } else if !quoted && byte == separator {
      return Some((&value[..index], Some(&value[index + 1..])));
    }
  }
  (!quoted && !escaped).then_some((value, None))
}

fn forwarded_value(value: &str) -> Option<Cow<'_, str>> {
  if !value.starts_with('"') {
    return Some(Cow::Borrowed(value));
  }
  let quoted = value.strip_prefix('"')?.strip_suffix('"')?;
  if !quoted.contains('\\') {
    return Some(Cow::Borrowed(quoted));
  }
  let mut decoded = String::with_capacity(quoted.len());
  let mut chars = quoted.chars();
  while let Some(character) = chars.next() {
    decoded.push(if character == '\\' {
      chars.next()?
    } else {
      character
    });
  }
  Some(Cow::Owned(decoded))
}

fn valid_authority(value: &str) -> Option<Authority> {
  let authority = value.parse::<Authority>().ok()?;
  if value.contains('@') || authority.host().is_empty() {
    return None;
  }
  let suffix = authority.as_str().strip_prefix(authority.host())?;
  if !suffix.is_empty() && (!suffix.starts_with(':') || authority.port_u16().is_none()) {
    return None;
  }
  Some(authority)
}

tako_rs_core::head_extractor! {
  impl<'a> Host {
    type Error = HostMissing;
    const ENTRIES: Entries = Entries::CONN.union(Entries::STATE);
    const READY: Ready = Ready::Always;
    |head| {
      (extract_host(head.headers, head.uri, head.extensions).map(Host)).ok_or(HostMissing)
    }
  }
}

/// The lowercase scheme that a proxy in [`UriPartsConfig`] names, else the URI's, else `https` on
/// TLS connections and `http` otherwise.
pub struct Scheme(pub String);

fn extract_scheme(headers: &HeaderMap, uri: &Uri, ext: &http::Extensions) -> String {
  if let Ok(Some(scheme)) = proxied(headers, ext, "x-forwarded-proto", "proto")
    && !scheme.is_empty()
  {
    return scheme.to_ascii_lowercase();
  }
  if let Some(s) = uri.scheme_str() {
    return s.to_ascii_lowercase();
  }
  if let Some(info) = ext.get::<tako_rs_core::conn_info::ConnInfo>()
    && info.tls.is_some()
  {
    return "https".into();
  }
  "http".into()
}

tako_rs_core::head_extractor! {
  impl<'a> Scheme {
    type Error = std::convert::Infallible;
    const ENTRIES: Entries = Entries::CONN.union(Entries::STATE);
    const READY: Ready = Ready::Always;
    |head| Ok(Self(extract_scheme(head.headers, head.uri, head.extensions)))
  }
}
