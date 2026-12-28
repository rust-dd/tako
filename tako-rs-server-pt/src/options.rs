//! Connection settings every worker uses, whichever runtime it runs.

use std::time::Duration;

use tako_rs_core::server_support::H1Options;
#[cfg(feature = "http2")]
use tako_rs_core::server_support::H2Options;
use tako_rs_core::server_support::UpgradeRegistry;

/// The multi-thread `Server`'s default handshake deadline.
#[cfg(feature = "tls")]
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A worker's HTTP/1.1 settings; `idle_timeout` comes from the header read timeout.
pub(crate) fn h1_options(idle_timeout: Option<Duration>, upgrades: UpgradeRegistry) -> H1Options {
  H1Options {
    idle_timeout: idle_timeout.filter(|timeout| !timeout.is_zero()),
    upgrades: Some(upgrades),
    ..H1Options::default()
  }
}

#[cfg(feature = "http2")]
pub(crate) fn h2_options(idle_timeout: Option<Duration>) -> H2Options {
  H2Options {
    idle_timeout: idle_timeout.filter(|timeout| !timeout.is_zero()),
    ..H2Options::default()
  }
}
