//! A `tracing-subscriber` formatter with source locations, installed by [`init_tracing`].

use parking_lot::Mutex;
pub use tracing::level_filters::LevelFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

static LEVEL: Mutex<LevelFilter> = Mutex::new(LevelFilter::DEBUG);

/// Sets the level [`init_tracing`] installs (default: DEBUG); it has no effect afterwards.
pub fn set_tracing_level(level_filter: LevelFilter) {
  *LEVEL.lock() = level_filter;
}

/// Installs the formatting subscriber as the global default; does nothing on later calls or
/// when another subscriber is already installed.
pub fn init_tracing() {
  use std::sync::Once;
  static INIT: Once = Once::new();
  INIT.call_once(|| {
    let _ = tracing_subscriber::registry()
      .with(
        tracing_subscriber::fmt::layer()
          .with_span_events(FmtSpan::CLOSE)
          .with_file(true)
          .with_line_number(true)
          .with_level(true)
          .with_filter(*LEVEL.lock()),
      )
      .try_init();
  });
}
