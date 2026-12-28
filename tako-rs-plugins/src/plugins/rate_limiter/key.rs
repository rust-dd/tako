use std::net::IpAddr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;

use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::PeerAddr;
use tako_rs_core::extractors::Entries;
use tako_rs_core::types::Request;

use super::config::Config;
use super::config::KeyFn;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BucketKey {
  Ip(IpAddr),
  Custom(String),
}

/// What names a request's bucket.
pub(crate) trait Keyed: Send + Sync + 'static {
  /// The request entries `of` reads.
  const ENTRIES: Entries;

  fn of(&self, request: &Request, config: &Config) -> Option<BucketKey>;
}

/// The peer's address, or the client's behind trusted proxies.
pub(crate) struct Peer;

impl Keyed for Peer {
  /// The state holds the trusted proxies.
  const ENTRIES: Entries = Entries::CONN.union(Entries::STATE);

  fn of(&self, request: &Request, config: &Config) -> Option<BucketKey> {
    peer_key(request, config)
  }
}

impl Keyed for KeyFn {
  const ENTRIES: Entries = Entries::ALL;

  fn of(&self, request: &Request, _: &Config) -> Option<BucketKey> {
    self(request).map(BucketKey::Custom)
  }
}

fn peer_key(request: &Request, config: &Config) -> Option<BucketKey> {
  let ip = if config.client_ip {
    tako_rs_extractors::ipaddr::IpAddr::resolve(request.extensions(), request.headers())
      .ok()?
      .0
  } else if let Some(info) = request.extensions().get::<ConnInfo>()
    && let PeerAddr::Ip(peer) = info.peer
  {
    peer.ip()
  } else {
    request.extensions().get::<SocketAddr>()?.ip()
  };
  let ip = match ip {
    IpAddr::V6(ip) => {
      if let Some(ip) = ip.to_ipv4_mapped() {
        IpAddr::V4(ip)
      } else {
        let mask = u128::MAX
          .checked_shl(128 - u32::from(config.ipv6_prefix))
          .unwrap_or(0);
        IpAddr::V6(Ipv6Addr::from(u128::from(ip) & mask))
      }
    }
    ip @ IpAddr::V4(_) => ip,
  };
  Some(BucketKey::Ip(ip))
}

impl BucketKey {
  pub(crate) fn storage_key(&self) -> std::borrow::Cow<'_, str> {
    match self {
      Self::Ip(ip) => format!("ip:{ip}").into(),
      Self::Custom(key) => key.as_str().into(),
    }
  }
}
