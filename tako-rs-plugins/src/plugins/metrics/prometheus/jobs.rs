use std::sync::Arc;
use std::time::Duration;

use prometheus::GaugeVec;
use prometheus::HistogramOpts;
use prometheus::HistogramVec;
use prometheus::IntCounterVec;
use prometheus::IntGaugeVec;
use prometheus::Opts;
use prometheus::Registry;
use prometheus::core::Collector;
use prometheus::core::Desc;
use prometheus::proto::MetricFamily;
use tako_rs_core::queue::Queue;

use super::super::jobs::DEFAULT_JOB_BUCKETS_SEC;
use super::super::jobs::Jobs;
use super::super::jobs::Queues;
use super::prometheus_backend::register_metric;

/// Counts and times the jobs of [`Queue`]s in a Prometheus registry.
///
/// # Examples
///
/// ```rust
/// use tako::plugins::metrics::PrometheusMetricsConfig;
/// use tako::plugins::metrics::PrometheusQueueMetrics;
/// use tako::queue::Queue;
/// use tako::router::Router;
///
/// let mut router = Router::new();
/// let queue = Queue::new();
///
/// let registry = PrometheusMetricsConfig::default().install(&mut router);
/// PrometheusQueueMetrics::new(&registry).observe("emails", &queue);
/// ```
pub struct PrometheusQueueMetrics {
  counts: Arc<Counts>,
  queues: Queues,
}

struct Counts {
  pushes: IntCounterVec,
  waits: HistogramVec,
  runs: HistogramVec,
  dead: IntCounterVec,
}

impl PrometheusQueueMetrics {
  /// Registers the metrics, with the default buckets for the times.
  pub fn new(registry: &Registry) -> Self {
    Self::with_buckets(registry, DEFAULT_JOB_BUCKETS_SEC.to_vec())
  }

  /// Panics if the buckets, in seconds, are not ascending, or if registration fails for any
  /// reason other than the metric already existing.
  pub fn with_buckets(registry: &Registry, buckets: Vec<f64>) -> Self {
    let counts = Counts {
      pushes: counter(
        "tako_queue_pushes_total",
        "Jobs that producers pushed",
        &["queue", "job", "outcome"],
      ),
      waits: histogram(
        "tako_queue_wait_seconds",
        "Time between when a job could run and its run",
        &["queue", "job"],
        &buckets,
      ),
      runs: histogram(
        "tako_queue_run_duration_seconds",
        "Time that a job's handler ran",
        &["queue", "job", "outcome"],
        &buckets,
      ),
      dead: counter(
        "tako_queue_dead_letters_total",
        "Jobs that were set aside for good",
        &["queue", "job"],
      ),
    };
    let queues = Queues::default();
    register_metric(registry, &counts.pushes, "queue_pushes_total");
    register_metric(registry, &counts.waits, "queue_wait_seconds");
    register_metric(registry, &counts.runs, "queue_run_duration_seconds");
    register_metric(registry, &counts.dead, "queue_dead_letters_total");
    register_metric(registry, &LevelCollector::new(queues.clone()), "queue_jobs");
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

impl Jobs for Counts {
  fn pushed(&self, [queue, job]: [&str; 2], outcome: &'static str) {
    (self.pushes)
      .with_label_values(&[queue, job, outcome])
      .inc();
  }

  fn waited(&self, [queue, job]: [&str; 2], time: Duration) {
    (self.waits)
      .with_label_values(&[queue, job])
      .observe(time.as_secs_f64());
  }

  fn ran(&self, [queue, job]: [&str; 2], outcome: &'static str, time: Duration) {
    (self.runs)
      .with_label_values(&[queue, job, outcome])
      .observe(time.as_secs_f64());
  }

  fn dead(&self, [queue, job]: [&str; 2]) {
    self.dead.with_label_values(&[queue, job]).inc();
  }
}

/// What a scrape reads from the queues themselves.
struct Levels {
  jobs: IntGaugeVec,
  bytes: IntGaugeVec,
  lag: GaugeVec,
  evictions: IntCounterVec,
}

impl Levels {
  fn new() -> Self {
    Self {
      jobs: IntGaugeVec::new(
        Opts::new("tako_queue_jobs", "Jobs in memory"),
        &["queue", "state"],
      )
      .expect("valid metric"),
      bytes: IntGaugeVec::new(
        Opts::new("tako_queue_payload_bytes", "Payload bytes in memory"),
        &["queue", "state"],
      )
      .expect("valid metric"),
      lag: GaugeVec::new(
        Opts::new(
          "tako_queue_lag_seconds",
          "How long the job that is next in line could have run already",
        ),
        &["queue"],
      )
      .expect("valid metric"),
      evictions: counter(
        "tako_queue_dead_letter_evictions_total",
        "Dead letters that were dropped for newer ones",
        &["queue"],
      ),
    }
  }

  fn collectors(&self) -> [&dyn Collector; 4] {
    [&self.jobs, &self.bytes, &self.lag, &self.evictions]
  }
}

/// Fills new [`Levels`] on each scrape, so that queues that are gone leave nothing behind.
#[derive(Clone)]
struct LevelCollector {
  queues: Queues,
  descriptions: Vec<Desc>,
}

impl LevelCollector {
  fn new(queues: Queues) -> Self {
    let levels = Levels::new();
    let descriptions = levels.collectors().map(Collector::desc);
    Self {
      queues,
      descriptions: descriptions.into_iter().flatten().cloned().collect(),
    }
  }
}

impl Collector for LevelCollector {
  fn desc(&self) -> Vec<&Desc> {
    self.descriptions.iter().collect()
  }

  fn collect(&self) -> Vec<MetricFamily> {
    let all = Levels::new();
    for (queue, level) in self.queues.levels() {
      for (state, count) in level.jobs {
        all.jobs.with_label_values(&[&queue, state]).set(count);
      }
      for (state, count) in level.bytes {
        all.bytes.with_label_values(&[&queue, state]).set(count);
      }
      (all.lag.with_label_values(&[&queue])).set(level.lag.as_secs_f64());
      (all.evictions.with_label_values(&[&queue])).inc_by(level.evictions);
    }
    let families = all.collectors().map(Collector::collect);
    families.into_iter().flatten().collect()
  }
}

fn counter(name: &str, help: &str, labels: &[&str]) -> IntCounterVec {
  IntCounterVec::new(Opts::new(name, help), labels).expect("valid metric")
}

fn histogram(name: &str, help: &str, labels: &[&str], buckets: &[f64]) -> HistogramVec {
  let options = HistogramOpts::new(name, help).buckets(buckets.to_vec());
  HistogramVec::new(options, labels).expect("latency buckets must be ascending")
}
