use std::sync::Arc;
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Histogram;
use opentelemetry::metrics::Meter;
use tako_rs_core::queue::Queue;

use super::super::jobs::DEFAULT_JOB_BUCKETS_SEC;
use super::super::jobs::Jobs;
use super::super::jobs::Queues;

/// Counts and times the jobs of [`Queue`]s with an OpenTelemetry meter.
///
/// # Examples
///
/// ```rust,no_run
/// # use tako::plugins::metrics::OtelQueueMetrics;
/// # let queue = tako::queue::Queue::new();
/// let meter = opentelemetry::global::meter("tako");
/// OtelQueueMetrics::new(&meter).observe("emails", &queue);
/// ```
pub struct OtelQueueMetrics {
  counts: Arc<Counts>,
  queues: Queues,
}

struct Counts {
  pushes: Counter<u64>,
  waits: Histogram<f64>,
  runs: Histogram<f64>,
  dead: Counter<u64>,
}

impl OtelQueueMetrics {
  /// Makes the instruments, with the default buckets for the times.
  pub fn new(meter: &Meter) -> Self {
    Self::with_buckets(meter, DEFAULT_JOB_BUCKETS_SEC.to_vec())
  }

  /// Takes the upper bounds of the buckets in seconds, in ascending order.
  pub fn with_buckets(meter: &Meter, buckets: Vec<f64>) -> Self {
    let histogram = |name: &'static str| {
      (meter.f64_histogram(name))
        .with_unit("s")
        .with_boundaries(buckets.clone())
        .build()
    };
    let counts = Counts {
      pushes: meter.u64_counter("tako_queue_pushes_total").build(),
      waits: histogram("tako_queue_wait_seconds"),
      runs: histogram("tako_queue_run_duration_seconds"),
      dead: meter.u64_counter("tako_queue_dead_letters_total").build(),
    };
    let queues = Queues::default();
    export_levels(meter, &queues);
    Self {
      counts: Arc::new(counts),
      queues,
    }
  }

  /// Counts the jobs of `queue` from now on, with `label` as their `queue` label. This does not
  /// keep the queue alive.
  pub fn observe(&self, label: &str, queue: &Queue) -> &Self {
    self.queues.observe(&self.counts, label, queue);
    self
  }
}

/// Reads the queues themselves on each export.
fn export_levels(meter: &Meter, queues: &Queues) {
  let all = queues.clone();
  meter
    .i64_observable_gauge("tako_queue_jobs")
    .with_callback(move |gauge| {
      for (queue, level) in all.levels() {
        for (state, count) in level.jobs {
          gauge.observe(count, &labels([("queue", &queue), ("state", state)]));
        }
      }
    })
    .build();
  let all = queues.clone();
  meter
    .i64_observable_gauge("tako_queue_payload_bytes")
    .with_unit("By")
    .with_callback(move |gauge| {
      for (queue, level) in all.levels() {
        for (state, count) in level.bytes {
          gauge.observe(count, &labels([("queue", &queue), ("state", state)]));
        }
      }
    })
    .build();
  let all = queues.clone();
  meter
    .f64_observable_gauge("tako_queue_lag_seconds")
    .with_unit("s")
    .with_callback(move |gauge| {
      for (queue, level) in all.levels() {
        gauge.observe(level.lag.as_secs_f64(), &labels([("queue", &queue)]));
      }
    })
    .build();
  let all = queues.clone();
  meter
    .u64_observable_counter("tako_queue_dead_letter_evictions_total")
    .with_callback(move |counter| {
      for (queue, level) in all.levels() {
        counter.observe(level.evictions, &labels([("queue", &queue)]));
      }
    })
    .build();
}

fn labels<const N: usize>(pairs: [(&'static str, &str); N]) -> [KeyValue; N] {
  pairs.map(|(key, value)| KeyValue::new(key, value.to_owned()))
}

impl Jobs for Counts {
  fn pushed(&self, [queue, job]: [&str; 2], outcome: &'static str) {
    let labels = labels([("queue", queue), ("job", job), ("outcome", outcome)]);
    self.pushes.add(1, &labels);
  }

  fn waited(&self, [queue, job]: [&str; 2], time: Duration) {
    let labels = labels([("queue", queue), ("job", job)]);
    self.waits.record(time.as_secs_f64(), &labels);
  }

  fn ran(&self, [queue, job]: [&str; 2], outcome: &'static str, time: Duration) {
    let labels = labels([("queue", queue), ("job", job), ("outcome", outcome)]);
    self.runs.record(time.as_secs_f64(), &labels);
  }

  fn dead(&self, [queue, job]: [&str; 2]) {
    let labels = labels([("queue", queue), ("job", job)]);
    self.dead.add(1, &labels);
  }
}
