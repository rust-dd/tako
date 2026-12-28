//! CIDR allow and deny lists matched against the transport peer IP; deny wins.
//! `X-Forwarded-For` is ignored because clients control it. An IPv4 client of an IPv6 listener
//! is matched by its IPv4 address.

use std::net::IpAddr;
use std::net::SocketAddr;

use http::StatusCode;
use ipnet::IpNet;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::PeerAddr;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;
use tako_rs_extractors::ipaddr::within;

#[derive(Clone)]
pub struct IpFilter {
  allow: Vec<IpNet>,
  deny: Vec<IpNet>,
  deny_unknown: bool,
  status: StatusCode,
}

impl Default for IpFilter {
  fn default() -> Self {
    Self::new()
  }
}

impl IpFilter {
  /// Builds an empty filter (everything allowed).
  pub fn new() -> Self {
    Self {
      allow: Vec::new(),
      deny: Vec::new(),
      deny_unknown: false,
      status: StatusCode::FORBIDDEN,
    }
  }

  /// Accepts a CIDR or a bare IP; a non-empty allow list rejects every IP outside it.
  pub fn allow(mut self, cidr: &str) -> Result<Self, ipnet::AddrParseError> {
    self.allow.push(parse_cidr(cidr)?);
    Ok(self)
  }

  /// Accepts a CIDR or a bare IP.
  pub fn deny(mut self, cidr: &str) -> Result<Self, ipnet::AddrParseError> {
    self.deny.push(parse_cidr(cidr)?);
    Ok(self)
  }

  /// Reject peers without an IP even with an empty allow list; defaults to false.
  /// A non-empty allow list always rejects peers without an IP.
  pub fn deny_unknown(mut self, deny: bool) -> Self {
    self.deny_unknown = deny;
    self
  }

  /// Override the default `403` rejection status.
  pub fn status(mut self, status: StatusCode) -> Self {
    self.status = status;
    self
  }
}

fn parse_cidr(cidr: &str) -> Result<IpNet, ipnet::AddrParseError> {
  if let Ok(net) = cidr.parse::<IpNet>() {
    return Ok(net);
  }
  // `IpNet` needs a prefix, so a bare address becomes a /32 or /128 here.
  // `AddrParseError` has no public constructor.
  let ip: IpAddr = cidr
    .parse()
    .map_err(|_| "invalid".parse::<IpNet>().unwrap_err())?;
  Ok(IpNet::from(ip))
}

fn peer_ip(req: &Request) -> Option<IpAddr> {
  if let Some(info) = req.extensions().get::<ConnInfo>()
    && let PeerAddr::Ip(sa) = &info.peer
  {
    return Some(sa.ip().to_canonical());
  }
  if let Some(sa) = req.extensions().get::<SocketAddr>() {
    return Some(sa.ip().to_canonical());
  }
  None
}

impl IpFilter {
  fn rejects(&self, peer: Option<IpAddr>) -> bool {
    let Some(ip) = peer else {
      return self.deny_unknown || !self.allow.is_empty();
    };
    let within = |nets: &[IpNet]| nets.iter().any(|net| within(net, ip));
    within(&self.deny) || !(self.allow.is_empty() || within(&self.allow))
  }
}

impl<M: Mode> Hook<M> for IpFilter {
  type Carry = ();

  const ENTRIES: Entries = Entries::CONN;

  fn before(&self, req: &mut Request) -> Result<(), Response> {
    if self.rejects(peer_ip(req)) {
      return Err(self.status.into_response());
    }
    Ok(())
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    After::Ready(response)
  }
}

install_hook!(IpFilter);
