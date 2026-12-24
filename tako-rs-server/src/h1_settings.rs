use tako_rs_core::server_support::H1Options;
use tako_rs_core::server_support::UpgradeRegistry;

use crate::ServerConfig;

/// The HTTP/1.1 settings of `config`; upgraded connections register with `upgrades`.
pub(crate) fn h1_options(config: &ServerConfig, upgrades: Option<UpgradeRegistry>) -> H1Options {
  H1Options {
    keep_alive: config.keep_alive,
    idle_timeout: config
      .header_read_timeout
      .filter(|timeout| !timeout.is_zero()),
    upgrades,
    ..H1Options::default()
  }
}
