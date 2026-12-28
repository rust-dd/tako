use prometheus::IntCounter;
use prometheus::IntGauge;
use prometheus::core::Collector;
use prometheus::core::Desc;
use prometheus::proto::MetricFamily;
use tako_rs_core::budget::MemoryPool;

/// Reads [`MemoryPool::process`] on each scrape.
#[derive(Clone)]
pub(super) struct Budget {
  held: IntGauge,
  limit: IntGauge,
  refusals: IntCounter,
}

impl Budget {
  pub(super) fn new() -> Self {
    Self {
      held: gauge(
        "tako_memory_budget_held_bytes",
        "Memory that unfinished bodies, messages and QUIC windows hold",
      ),
      limit: gauge(
        "tako_memory_budget_limit_bytes",
        "The most that they may hold together",
      ),
      refusals: IntCounter::new(
        "tako_memory_budget_refusals_total",
        "Bodies and messages that the budget refused",
      )
      .expect("valid metric"),
    }
  }
}

impl Collector for Budget {
  fn desc(&self) -> Vec<&Desc> {
    [self.held.desc(), self.limit.desc(), self.refusals.desc()].concat()
  }

  fn collect(&self) -> Vec<MetricFamily> {
    let pool = MemoryPool::process();
    // Of this scrape alone, as two at once would add to the same counter.
    let now = Self::new();
    now.held.set(bytes(pool.held()));
    now.limit.set(bytes(pool.limit()));
    now.refusals.inc_by(pool.refused());
    [
      now.held.collect(),
      now.limit.collect(),
      now.refusals.collect(),
    ]
    .concat()
  }
}

fn bytes(bytes: usize) -> i64 {
  i64::try_from(bytes).unwrap_or(i64::MAX)
}

fn gauge(name: &str, help: &str) -> IntGauge {
  IntGauge::new(name, help).expect("valid metric")
}
